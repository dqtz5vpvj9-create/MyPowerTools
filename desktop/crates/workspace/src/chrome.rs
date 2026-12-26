use cpui::accesskit::Role;
use cpui::{Align, ButtonVariant, IconName, Shortcut, Side, Style, Theme, Ui};
use serde_json::json;

use crate::snapshot::{
    SnapshotView, connection_state, format_core_memory, is_tool_route, resolve_tool_icon,
    route_display_title,
};
use crate::theme::WorkspacePalette;
use crate::widgets::{
    FocusSurface, brand_mark, focus_surface, landmark, status_dot, status_pill, tone_colors,
};
use crate::{Workspace, WorkspaceEvent, emit};

pub(crate) const SIDEBAR_WIDTH: f32 = 216.0;
pub(crate) const SIDEBAR_RAIL_WIDTH: f32 = 52.0;
pub(crate) const HEADER_HEIGHT: f32 = 44.0;
pub(crate) const STATUS_BAR_HEIGHT: f32 = 26.0;
pub(crate) const AUTO_COLLAPSE_WIDTH: f32 = 820.0;
pub(crate) const HARD_COLLAPSE_WIDTH: f32 = 620.0;

const MAX_SIDEBAR_FAVORITES: usize = 8;
const MAX_SIDEBAR_RECENT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavGroup {
    Notifications,
    System,
}

impl NavGroup {
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Notifications => "notifications",
            Self::System => "system",
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Notifications => "通知与记录",
            Self::System => "系统管理",
        }
    }

    const fn menu_align(self) -> Align {
        match self {
            Self::Notifications => Align::Start,
            Self::System => Align::End,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NavDestination {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) icon: IconName,
    pub(crate) windows_only: bool,
}

const NOTIFICATION_DESTINATIONS: &[NavDestination] = &[
    NavDestination {
        id: "activity",
        label: "活动记录",
        icon: IconName::History,
        windows_only: false,
    },
    NavDestination {
        id: "logs",
        label: "运行日志",
        icon: IconName::FileText,
        windows_only: false,
    },
    NavDestination {
        id: "diagnostics",
        label: "系统检测",
        icon: IconName::Bug,
        windows_only: false,
    },
];

const SYSTEM_DESTINATIONS: &[NavDestination] = &[
    NavDestination {
        id: "services",
        label: "后台服务",
        icon: IconName::Server,
        windows_only: false,
    },
    NavDestination {
        id: "modules",
        label: "功能组件",
        icon: IconName::Modules,
        windows_only: false,
    },
    NavDestination {
        id: "permissions",
        label: "权限记录",
        icon: IconName::ShieldCheck,
        windows_only: false,
    },
    NavDestination {
        id: "packages",
        label: "更新与安装包",
        icon: IconName::Package,
        windows_only: false,
    },
    NavDestination {
        id: "settings",
        label: "设置",
        icon: IconName::Settings,
        windows_only: false,
    },
    NavDestination {
        id: "shortcuts",
        label: "快捷键",
        icon: IconName::Keyboard,
        windows_only: false,
    },
    NavDestination {
        id: "ddns",
        label: "动态域名解析",
        icon: IconName::Globe,
        windows_only: true,
    },
];

pub(crate) fn group_destinations(
    group: NavGroup,
    is_windows: bool,
) -> impl Iterator<Item = NavDestination> {
    let items = match group {
        NavGroup::Notifications => NOTIFICATION_DESTINATIONS,
        NavGroup::System => SYSTEM_DESTINATIONS,
    };
    items
        .iter()
        .copied()
        .filter(move |item| !item.windows_only || is_windows)
}

pub(crate) fn group_tooltip(group: NavGroup, is_windows: bool) -> String {
    let labels: Vec<&str> = group_destinations(group, is_windows)
        .map(|item| item.label)
        .collect();
    labels.join("、")
}

/// Returns the active destination to highlight on a group trigger button.
/// `"settings"` has its own pinned main-rail link with `AriaCurrent::Page`, so it is excluded
/// from highlighting the system dropdown trigger to avoid duplicate active indicators.
pub(crate) fn active_group_destination(
    group: NavGroup,
    route: &str,
    is_windows: bool,
) -> Option<NavDestination> {
    group_destinations(group, is_windows).find(|item| {
        if group == NavGroup::System && item.id == "settings" {
            return false;
        }
        route.eq_ignore_ascii_case(item.id)
    })
}

fn sidebar_width(t: &Theme) -> f32 {
    (SIDEBAR_WIDTH * t.text_scale.clamp(1.0, 1.35)).round()
}

fn sidebar_rail_width(t: &Theme) -> f32 {
    SIDEBAR_RAIL_WIDTH
        .max(t.font_size + 2.0 + 36.0)
        .ceil()
}

fn header_height(t: &Theme) -> f32 {
    HEADER_HEIGHT.max(t.control_height + 14.0).ceil()
}

fn status_bar_height(t: &Theme) -> f32 {
    STATUS_BAR_HEIGHT.max(t.font_size_sm + 14.0).ceil()
}

pub(crate) fn render_shell(
    ws: &mut Workspace,
    ui: &mut Ui<'_>,
    route: &str,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
    render_body: impl FnOnce(&mut Workspace, &mut Ui<'_>, &mut Option<WorkspaceEvent>),
) {
    let t = &palette.theme;
    let window_width = ui.window_size().0;
    let collapsed = ws.sidebar_collapsed(window_width);
    let side_w = if collapsed {
        sidebar_rail_width(t)
    } else {
        sidebar_width(t)
    };
    let content_width = (window_width - side_w - 1.0).max(0.0);

    ui.column().fill().bg(t.background).children(|ui| {
        // Middle split: left navigation rail + right header/content pane.
        ui.row().w_fill().h_fill().children(|ui| {
            render_sidebar(ui, route, snapshot, palette, side_w, collapsed, event);
            ui.vertical_separator();

            ui.column()
                .w_fill()
                .h_fill()
                .bg(t.background)
                .children(|ui| {
                    render_header(
                        ws,
                        ui,
                        route,
                        snapshot,
                        palette,
                        window_width,
                        content_width,
                        collapsed,
                        event,
                    );
                    ui.separator();

                    ui.column()
                        .w_fill()
                        .h_fill()
                        .overflow_hidden()
                        .children(|ui| {
                            render_body(ws, ui, event);
                        });
                });
        });

        ui.separator();
        render_status_bar(ui, snapshot, palette, window_width, event);
    });
}

fn render_sidebar(
    ui: &mut Ui<'_>,
    route: &str,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    width: f32,
    collapsed: bool,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let head_h = header_height(t);
    let rail_style = Style::column()
        .w(width)
        .h_fill()
        .bg(palette.rail_bg)
        .overflow_hidden();

    landmark(ui, Role::Navigation, "主导航", rail_style, |ui| {
        // Identity band aligned with the top header bar hairline.
        let brand_style = if collapsed {
            Style::row().w_fill().h(head_h).center()
        } else {
            Style::row()
                .w_fill()
                .h(head_h)
                .px(12)
                .gap(9)
                .items_center()
        };
        ui.container(brand_style).children(|ui| {
            brand_mark(ui, palette, 22.0);
            if !collapsed {
                ui.text("MyPowerTools")
                    .text_size(13.5)
                    .font_semibold()
                    .text_color(t.foreground)
                    .truncate();
            }
        });
        ui.separator();

        // Collapsed padding keeps the native sidebar_item icon centered at any text scale.
        let nav_px = if collapsed { 10.0 } else { 8.0 };

        // Primary destinations pinned at top.
        ui.column()
            .w_fill()
            .px(nav_px)
            .pt(8)
            .pb(6)
            .gap(2)
            .children(|ui| {
                if !collapsed {
                    sidebar_section_label(ui, palette, "导航");
                }
                if sidebar_nav_item(
                    ui,
                    palette,
                    collapsed,
                    route == "home",
                    IconName::Home,
                    "工作台",
                    None,
                    false,
                ) {
                    emit(event, "navigate", json!({ "id": "home" }));
                }
                let tool_badge = (!snapshot.tools.is_empty()).then(|| snapshot.tools.len().to_string());
                if sidebar_nav_item(
                    ui,
                    palette,
                    collapsed,
                    route == "tools",
                    IconName::Modules,
                    "全部工具",
                    tool_badge.as_deref(),
                    false,
                ) {
                    emit(event, "navigate", json!({ "id": "tools" }));
                }
                let unread_badge = (snapshot.unread > 0).then(|| {
                    if snapshot.unread > 99 {
                        "99+".to_string()
                    } else {
                        snapshot.unread.to_string()
                    }
                });
                if collapsed {
                    if sidebar_nav_item(
                        ui,
                        palette,
                        true,
                        route == "notifications",
                        IconName::Bell,
                        "通知中心",
                        unread_badge.as_deref(),
                        snapshot.unread > 0,
                    ) {
                        emit(event, "navigate", json!({ "id": "notifications" }));
                    }
                    ui.row().w_fill().center().children(|ui| {
                        render_sidebar_group_menu(
                            ui,
                            palette,
                            route,
                            NavGroup::Notifications,
                            true,
                            event,
                        );
                    });
                } else {
                    ui.row().w_fill().gap(2).items_center().children(|ui| {
                        if sidebar_nav_item(
                            ui,
                            palette,
                            false,
                            route == "notifications",
                            IconName::Bell,
                            "通知中心",
                            unread_badge.as_deref(),
                            snapshot.unread > 0,
                        ) {
                            emit(event, "navigate", json!({ "id": "notifications" }));
                        }
                        render_sidebar_group_menu(
                            ui,
                            palette,
                            route,
                            NavGroup::Notifications,
                            false,
                            event,
                        );
                    });
                }
            });

        // Scrollable favorites and recent tools.
        let favorites = snapshot.favorite_tools();
        let recent = snapshot.sidebar_recent_tools(MAX_SIDEBAR_RECENT);

        ui.scroll()
            .w_fill()
            .h_fill()
            .px(nav_px)
            .pb(8)
            .gap(2)
            .children(|ui| {
                if !favorites.is_empty() {
                    ui.column().w_fill().pt(6).gap(2).children(|ui| {
                        if collapsed {
                            ui.separator();
                        } else {
                            sidebar_section_label(ui, palette, "收藏");
                        }
                        for tool in favorites.iter().take(MAX_SIDEBAR_FAVORITES) {
                            let icon = resolve_tool_icon(tool);
                            let selected = route.eq_ignore_ascii_case(&tool.id);
                            let badge = (!tool.is_enabled()).then_some("已禁用");
                            ui.key(&tool.id, |ui| {
                                if sidebar_nav_item(
                                    ui,
                                    palette,
                                    collapsed,
                                    selected,
                                    icon,
                                    &tool.title,
                                    badge,
                                    false,
                                ) {
                                    emit(event, "navigate", json!({ "id": tool.id }));
                                }
                            });
                        }
                    });
                }

                if !recent.is_empty() {
                    ui.column().w_fill().pt(8).gap(2).children(|ui| {
                        if collapsed {
                            ui.separator();
                        } else {
                            sidebar_section_label(ui, palette, "最近");
                        }
                        for tool in &recent {
                            let icon = resolve_tool_icon(tool);
                            let selected = route.eq_ignore_ascii_case(&tool.id);
                            let badge = (!tool.is_enabled()).then_some("已禁用");
                            ui.key(&tool.id, |ui| {
                                if sidebar_nav_item(
                                    ui,
                                    palette,
                                    collapsed,
                                    selected,
                                    icon,
                                    &tool.title,
                                    badge,
                                    false,
                                ) {
                                    emit(event, "navigate", json!({ "id": tool.id }));
                                }
                            });
                        }
                    });
                }
            });

        // Bottom pinned system & settings links.
        ui.separator();
        ui.column().w_fill().px(nav_px).py(7).gap(2).children(|ui| {
            if collapsed {
                if sidebar_nav_item(
                    ui,
                    palette,
                    true,
                    route == "system",
                    IconName::Cpu,
                    "系统状态",
                    None,
                    false,
                ) {
                    emit(event, "navigate", json!({ "id": "system" }));
                }
                ui.row().w_fill().center().children(|ui| {
                    render_sidebar_group_menu(ui, palette, route, NavGroup::System, true, event);
                });
            } else {
                ui.row().w_fill().gap(2).items_center().children(|ui| {
                    if sidebar_nav_item(
                        ui,
                        palette,
                        false,
                        route == "system",
                        IconName::Cpu,
                        "系统状态",
                        None,
                        false,
                    ) {
                        emit(event, "navigate", json!({ "id": "system" }));
                    }
                    render_sidebar_group_menu(ui, palette, route, NavGroup::System, false, event);
                });
            }
            if sidebar_nav_item(
                ui,
                palette,
                collapsed,
                route == "settings",
                IconName::Settings,
                "设置",
                None,
                false,
            ) {
                emit(event, "navigate", json!({ "id": "settings" }));
            }
        });
    });
}

fn sidebar_section_label(ui: &mut Ui<'_>, palette: &WorkspacePalette, text: &str) {
    let fg = palette.theme.muted_foreground;
    ui.row().w_fill().px(8).pt(4).pb(2).children(|ui| {
        ui.text(text)
            .text_size(11)
            .font_medium()
            .text_color(fg.alpha(0.88))
            .truncate();
    });
}

fn group_trigger_theme(palette: &WorkspacePalette, active: bool) -> Theme {
    let mut theme = palette.theme;
    if active {
        theme.secondary = palette.cobalt_soft;
        theme.secondary_foreground = palette.cobalt_ink;
    } else {
        theme.foreground = palette.theme.muted_foreground;
        theme.muted = if palette.is_dark {
            palette.theme.foreground.alpha(0.08)
        } else {
            palette.theme.foreground.alpha(0.07)
        };
    }
    theme
}

fn render_sidebar_group_menu(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    route: &str,
    group: NavGroup,
    collapsed: bool,
    event: &mut Option<WorkspaceEvent>,
) {
    let is_windows = cfg!(windows);
    let active_child = active_group_destination(group, route, is_windows);
    let icon = if collapsed {
        IconName::More
    } else {
        IconName::ChevronRight
    };
    let variant = if active_child.is_some() {
        ButtonVariant::Secondary
    } else {
        ButtonVariant::Ghost
    };
    let tooltip = group_tooltip(group, is_windows);
    let trigger_theme = group_trigger_theme(palette, active_child.is_some());

    ui.key(group.id(), |ui| {
        let trigger = ui.with_theme(trigger_theme, |ui| {
            let mut btn = ui
                .button(group.label())
                .icon(icon)
                .variant(variant)
                .small()
                .icon_only()
                .tooltip(&tooltip);
            if let Some(active) = active_child {
                btn = btn.aria_description(format!("当前：{}", active.label));
            }
            btn.response()
        });

        ui.dropdown_menu(&trigger)
            .side(Side::Right)
            .align(group.menu_align())
            .children(|ui| {
                ui.menu_label(group.label());
                for item in group_destinations(group, is_windows) {
                    let is_current = route.eq_ignore_ascii_case(item.id);
                    let item_theme = if is_current {
                        let mut active_theme = palette.theme;
                        active_theme.foreground = palette.cobalt_ink;
                        active_theme
                    } else {
                        palette.theme
                    };
                    ui.key(item.id, |ui| {
                        ui.with_theme(item_theme, |ui| {
                            let mut row = ui.menu_item(item.label).icon(item.icon);
                            if is_current {
                                row = row.aria_description("当前页面");
                            }
                            if row.clicked() {
                                emit(event, "navigate", json!({ "id": item.id }));
                            }
                        });
                    });
                }
            });
    });
}

#[allow(clippy::too_many_arguments)]
fn sidebar_nav_item(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    collapsed: bool,
    selected: bool,
    icon: IconName,
    label: &str,
    badge: Option<&str>,
    dot_when_collapsed: bool,
) -> bool {
    let aria = match badge {
        Some(text) => format!("{label} ({text})"),
        None => label.to_string(),
    };
    let item_theme = palette.sidebar_theme(selected);

    ui.stack().w_fill().children(|ui| {
        let triggered = ui.with_theme(item_theme, |ui| {
            let mut is_active = selected;
            let visible_text = if collapsed { "" } else { label };
            let mut item = ui.sidebar_item(&mut is_active, true, visible_text).icon(icon);
            if collapsed {
                item = item.aria_label(&aria).tooltip(&aria);
            } else if let Some(badge_text) = badge {
                item = item.badge(badge_text);
            }
            let resp = item.response();
            resp.changed() || resp.clicked()
        });

        if dot_when_collapsed && collapsed {
            ui.row()
                .absolute()
                .top(4)
                .right(4)
                .children(|ui| status_dot(ui, palette.cobalt_ink, 6.0));
        }

        if selected {
            ui.row()
                .w(3)
                .h(16)
                .bg(palette.cobalt_ink)
                .rounded_full()
                .self_center()
                .justify_self_start();
        }

        triggered
    })
}

#[allow(clippy::too_many_arguments)]
fn render_header(
    ws: &mut Workspace,
    ui: &mut Ui<'_>,
    route: &str,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    window_width: f32,
    content_width: f32,
    collapsed: bool,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let compact = content_width < 690.0;
    let narrow_search = content_width < 460.0;
    let head_h = header_height(t);
    let toggle_icon = if collapsed {
        IconName::SidebarCollapsed
    } else {
        IconName::Sidebar
    };
    let toggle_label = if collapsed {
        "展开侧栏"
    } else {
        "收起侧栏"
    };

    ui.row()
        .w_fill()
        .h(head_h)
        .px(if compact { 10 } else { 12 })
        .gap(if compact { 8 } else { 10 })
        .bg(palette.header_bg)
        .items_center()
        .children(|ui| {
            if ui
                .button(toggle_label)
                .icon(toggle_icon)
                .ghost()
                .small()
                .icon_only()
                .tooltip(toggle_label)
                .clicked()
            {
                ws.toggle_sidebar(window_width);
            }

            // Semantic breadcrumb for tool pages; concise title elsewhere.
            if is_tool_route(route) {
                let to_tools = ui.breadcrumb().children(|path| {
                    let back = path.item("全部工具").clicked();
                    path.current(route_display_title(route, snapshot));
                    back
                });
                if to_tools {
                    emit(event, "navigate", json!({ "id": "tools" }));
                }
            } else {
                ui.text(route_display_title(route, snapshot))
                    .text_size(13.5)
                    .font_semibold()
                    .text_color(t.foreground)
                    .truncate();
            }

            ui.spacer();

            // Search / Command Palette trigger.
            if narrow_search {
                if ui
                    .button("打开快捷搜索")
                    .icon(IconName::Search)
                    .outline()
                    .small()
                    .icon_only()
                    .tooltip("搜索工具或功能")
                    .clicked()
                {
                    emit(event, "palette", json!({}));
                }
            } else {
                let trigger_width = if compact {
                    (164.0 * t.text_scale.clamp(1.0, 1.2)).round()
                } else {
                    (272.0 * t.text_scale.clamp(1.0, 1.25)).round()
                };
                let trigger_height = (28.0_f32).max(t.control_height - 2.0);
                let activated = focus_surface(
                    ui,
                    Role::Button,
                    "打开快捷搜索",
                    Some("搜索工具或功能"),
                    Some("搜索工具或功能"),
                    FocusSurface {
                        outer: Style::stack()
                            .w(trigger_width)
                            .h(trigger_height)
                            .bg(t.background)
                            .border(1, t.border)
                            .rounded(t.radius),
                        inner: Style::row().fill().px(9).gap(7).items_center(),
                        hover_bg: palette.subtle_hover,
                        active_bg: t.muted,
                        hover_border: Some(t.border_strong),
                        disabled: false,
                        radius: t.radius,
                        build: move |ui: &mut Ui<'_>| {
                            ui.icon(IconName::Search)
                                .size(13)
                                .text_color(t.muted_foreground);
                            ui.text("搜索工具或功能…")
                                .text_sm()
                                .text_color(t.muted_foreground)
                                .truncate()
                                .w_fill();
                            if !compact {
                                ui.kbd(Shortcut::command('k'));
                            }
                        },
                    },
                );
                if activated {
                    emit(event, "palette", json!({}));
                }
            }

            // Service indicator pill (navigates to system status).
            let (conn_text, conn_tone) =
                connection_state(snapshot.connected, snapshot.service_error.as_deref());
            let (dot_color, _) = tone_colors(palette, conn_tone);
            let service_desc = snapshot.service_error.as_deref();
            let service_tip = snapshot
                .service_error
                .as_deref()
                .map(|err| format!("{conn_text}：{err}"))
                .unwrap_or_else(|| {
                    if compact {
                        conn_text.to_string()
                    } else {
                        "查看系统状态".to_string()
                    }
                });
            let service_activated = if compact {
                let side = (26.0_f32).max(t.control_height_sm);
                focus_surface(
                    ui,
                    Role::Button,
                    conn_text,
                    service_desc,
                    Some(&service_tip),
                    FocusSurface {
                        outer: Style::stack()
                            .size(side, side)
                            .bg(t.background)
                            .border(1, t.border)
                            .rounded(9999),
                        inner: Style::row().fill().center(),
                        hover_bg: palette.subtle_hover,
                        active_bg: t.muted,
                        hover_border: Some(t.border_strong),
                        disabled: false,
                        radius: 9999.0,
                        build: move |ui: &mut Ui<'_>| status_dot(ui, dot_color, 7.0),
                    },
                )
            } else {
                focus_surface(
                    ui,
                    Role::Button,
                    conn_text,
                    service_desc,
                    Some(&service_tip),
                    FocusSurface {
                        outer: Style::stack().rounded(9999),
                        inner: Style::row(),
                        hover_bg: palette.subtle_hover,
                        active_bg: t.muted,
                        hover_border: None,
                        disabled: false,
                        radius: 9999.0,
                        build: move |ui: &mut Ui<'_>| {
                            status_pill(ui, palette, conn_text, conn_tone);
                        },
                    },
                )
            };
            if service_activated {
                emit(event, "navigate", json!({ "id": "system" }));
            }
        });
}

fn render_status_bar(
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    window_width: f32,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let bar_h = status_bar_height(t);
    let compact = window_width < 600.0;
    let (conn_text, conn_tone) =
        connection_state(snapshot.connected, snapshot.service_error.as_deref());
    let (dot_color, _) = tone_colors(palette, conn_tone);
    let active_tasks = snapshot.active_task_count();
    let service_desc = snapshot.service_error.as_deref();
    let service_tip = snapshot
        .service_error
        .as_deref()
        .map(|err| format!("{conn_text}：{err}"));

    ui.row()
        .w_fill()
        .h(bar_h)
        .px(if compact { 8 } else { 12 })
        .gap(if compact { 6 } else { 8 })
        .bg(palette.rail_bg)
        .items_center()
        .tabular_nums(true)
        .children(|ui| {
            let service_activated = focus_surface(
                ui,
                Role::Button,
                conn_text,
                service_desc,
                service_tip.as_deref(),
                FocusSurface {
                    outer: Style::stack().rounded(t.radius_sm),
                    inner: Style::row().px(4).py(2).gap(5).items_center(),
                    hover_bg: t.foreground.alpha(0.05),
                    active_bg: t.foreground.alpha(0.08),
                    hover_border: None,
                    disabled: false,
                    radius: t.radius_sm,
                    build: move |ui: &mut Ui<'_>| {
                        status_dot(ui, dot_color, 6.0);
                        ui.text(conn_text)
                            .text_size(11.5)
                            .text_color(t.muted_foreground)
                            .truncate();
                    },
                },
            );
            if service_activated {
                emit(event, "navigate", json!({ "id": "system" }));
            }

            ui.text("·")
                .text_size(11.5)
                .text_color(t.muted_foreground.alpha(0.55));

            let unread_text = format!("{} 条未读", snapshot.unread);
            let unread_activated = focus_surface(
                ui,
                Role::Link,
                &unread_text,
                None,
                None,
                FocusSurface {
                    outer: Style::stack().rounded(t.radius_sm),
                    inner: Style::row().px(4).py(2).items_center(),
                    hover_bg: t.foreground.alpha(0.05),
                    active_bg: t.foreground.alpha(0.08),
                    hover_border: None,
                    disabled: false,
                    radius: t.radius_sm,
                    build: |ui: &mut Ui<'_>| {
                        let color = if snapshot.unread > 0 {
                            palette.cobalt_ink
                        } else {
                            t.muted_foreground
                        };
                        ui.text(&unread_text)
                            .text_size(11.5)
                            .text_color(color)
                            .truncate();
                    },
                },
            );
            if unread_activated {
                emit(event, "navigate", json!({ "id": "notifications" }));
            }

            if active_tasks > 0 {
                ui.text("·")
                    .text_size(11.5)
                    .text_color(t.muted_foreground.alpha(0.55));
                let task_text = format!("{active_tasks} 项任务进行中");
                let task_activated = focus_surface(
                    ui,
                    Role::Link,
                    &task_text,
                    None,
                    None,
                    FocusSurface {
                        outer: Style::stack().rounded(t.radius_sm),
                        inner: Style::row().px(4).py(2).items_center(),
                        hover_bg: t.foreground.alpha(0.05),
                        active_bg: t.foreground.alpha(0.08),
                        hover_border: None,
                        disabled: false,
                        radius: t.radius_sm,
                        build: |ui: &mut Ui<'_>| {
                            ui.text(&task_text)
                                .text_size(11.5)
                                .text_color(palette.cobalt_ink)
                                .truncate();
                        },
                    },
                );
                if task_activated {
                    emit(event, "navigate", json!({ "id": "home" }));
                }
            }

            ui.spacer();

            // Hide core memory completely when missing or zero.
            if let Some(mib) = snapshot.core_mib {
                ui.row().gap(5).items_center().children(|ui| {
                    ui.text("后台内存")
                        .text_size(11.5)
                        .text_color(t.muted_foreground);
                    ui.text(format_core_memory(mib))
                        .text_size(11.5)
                        .font_medium()
                        .tabular_nums(true)
                        .text_color(t.foreground.alpha(0.84));
                });
            }
        });
}
