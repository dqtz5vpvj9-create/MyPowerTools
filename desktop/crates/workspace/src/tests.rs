use cpui::accesskit::{
    Action, ActionData, ActionRequest, AriaCurrent, Node, NodeId, Role, Toggled, TreeId,
};
use cpui::{App, Appearance, Context, IconName, Key, Offscreen, Shortcut, TextScale, Theme, Tone, Ui};
use serde_json::{Value, json};

use crate::chrome::{NavGroup, active_group_destination, group_destinations, group_tooltip};
use crate::snapshot::{
    SnapshotView, alert_level, format_core_memory, icon_from_name, is_tool_route,
    resolve_tool_icon, route_display_title, search_score, task_status, tool_status,
    tool_status_for,
};
use crate::{Workspace, dark_theme, light_theme};

fn sample_snapshot() -> Value {
    json!({
        "tools": [
            {
                "id": "paste-image",
                "title": "剪贴板图片",
                "description": "将剪贴板图片保存为本地文件或 Markdown 链接",
                "category": "效率",
                "state": "ready",
                "favorite": true
            },
            {
                "id": "ime-manager",
                "title": "输入法管理",
                "description": "按应用自动切换输入法状态",
                "category": "系统",
                "state": "degraded",
                "favorite": false
            },
            {
                "id": "remote-notifications",
                "title": "远程通知",
                "description": "同步手机通知并在桌面端快速响应",
                "category": "协作",
                "state": "connected",
                "favorite": false
            },
            {
                "id": "file-transfer",
                "title": "文件传输",
                "description": "局域网快速收发文件与文本",
                "category": "协作",
                "state": "error",
                "favorite": false
            }
        ],
        "recent": ["remote-notifications", "paste-image", "missing-tool"],
        "tasks": [
            {
                "id": "sync-index",
                "title": "同步工具索引",
                "progress": 0.64,
                "state": "running"
            },
            {
                "id": "cleanup-cache",
                "title": "清理过期缓存",
                "progress": 1.0,
                "state": "completed"
            }
        ],
        "alerts": [
            {
                "title": "输入法监听降级",
                "body": "需要重新检查辅助功能权限以恢复自动切换。",
                "tool": "ime-manager"
            }
        ],
        "activity": [
            {
                "title": "已导出 3 张剪贴板图片",
                "time": "10:42",
                "tool": "paste-image"
            },
            {
                "title": "配置备份已完成",
                "time": "09:15",
                "tool": ""
            }
        ],
        "connected": true,
        "unread": 5,
        "coreMiB": 48.3
    })
}

struct Harness {
    workspace: Workspace,
    route: String,
    snapshot: Value,
    events: Vec<(String, Value)>,
    delegated_calls: usize,
    delegated_label: String,
}

impl Harness {
    fn new(route: &str, snapshot: Value) -> Self {
        Self {
            workspace: Workspace::default(),
            route: route.to_string(),
            snapshot,
            events: Vec::new(),
            delegated_calls: 0,
            delegated_label: "自定义子页面内容".to_string(),
        }
    }
}

impl App for Harness {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let label = self.delegated_label.clone();
        let called = &mut self.delegated_calls;
        let event = self.workspace.show(ui, &self.route, &self.snapshot, |ui| {
            *called += 1;
            ui.column().fill().p(20).children(|ui| {
                ui.heading(&label);
            });
        });
        if let Some(ev) = event {
            self.events.push(ev);
        }
    }
}

fn node_matches(node: &Node, label_contains: &str) -> bool {
    node.label().is_some_and(|s| s.contains(label_contains))
        || node.value().is_some_and(|s| s.contains(label_contains))
        || node
            .placeholder()
            .is_some_and(|s| s.contains(label_contains))
}

fn node_of(ctx: &Context, id: NodeId) -> Option<Node> {
    ctx.accessibility()
        .nodes
        .into_iter()
        .find(|(nid, _)| *nid == id)
        .map(|(_, node)| node)
}

fn find_node(ctx: &Context, role: Role, label_contains: &str) -> NodeId {
    let tree = ctx.accessibility();
    tree.nodes
        .iter()
        .find_map(|(id, node)| {
            if node.role() == role && node_matches(node, label_contains) {
                Some(*id)
            } else {
                None
            }
        })
        .unwrap_or_else(|| {
            let summary: Vec<String> = tree
                .nodes
                .iter()
                .map(|(_, n)| {
                    format!(
                        "{:?}(label={:?}, value={:?})",
                        n.role(),
                        n.label(),
                        n.value()
                    )
                })
                .collect();
            panic!(
                "missing node role={role:?} matching {label_contains:?}; tree: {}",
                summary.join(", ")
            );
        })
}

fn find_node_exact(ctx: &Context, role: Role, exact_label: &str) -> NodeId {
    let tree = ctx.accessibility();
    tree.nodes
        .iter()
        .find_map(|(id, node)| {
            if node.role() == role && node.label() == Some(exact_label) {
                Some(*id)
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("missing node role={role:?} label={exact_label:?}"))
}

fn find_breadcrumb_link(ctx: &Context, label: &str) -> NodeId {
    let tree = ctx.accessibility();
    let (_, nav) = tree
        .nodes
        .iter()
        .find(|(_, node)| node.role() == Role::Navigation && node.label() != Some("主导航"))
        .expect("missing breadcrumb navigation landmark");
    nav.children()
        .iter()
        .copied()
        .find(|child_id| {
            tree.nodes.iter().any(|(id, node)| {
                *id == *child_id && node.role() == Role::Link && node.label() == Some(label)
            })
        })
        .unwrap_or_else(|| panic!("missing breadcrumb link {label:?}"))
}

fn has_role_label(ctx: &Context, role: Role, needle: &str) -> bool {
    let tree = ctx.accessibility();
    tree.nodes.iter().any(|(_, node)| {
        node.role() == role
            && (node.label().is_some_and(|s| s.contains(needle))
                || node.value().is_some_and(|s| s.contains(needle)))
    })
}

fn has_text(ctx: &Context, needle: &str) -> bool {
    let tree = ctx.accessibility();
    tree.nodes.iter().any(|(_, node)| {
        node.label().is_some_and(|s| s.contains(needle))
            || node.value().is_some_and(|s| s.contains(needle))
    })
}

fn click_node(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, node: NodeId) {
    let req = ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: node,
        data: None,
    };
    assert!(
        ctx.accessibility_action(req),
        "action rejected for {node:?}"
    );
    ctx.frame(target, app);
}

fn focus_node(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, node: NodeId) {
    let req = ActionRequest {
        action: Action::Focus,
        target_tree: TreeId::ROOT,
        target_node: node,
        data: None,
    };
    assert!(
        ctx.accessibility_action(req),
        "focus rejected for {node:?}"
    );
    ctx.frame(target, app);
    assert_eq!(ctx.accessibility().focus, node, "focus did not land on node");
}

fn press_key(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, key: Key) {
    ctx.input.push_key(key);
    ctx.frame(target, app);
}

fn press_shift_tab(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness) {
    ctx.input.shift = true;
    ctx.input.push_key(Key::Tab);
    ctx.frame(target, app);
    ctx.input.shift = false;
}

fn pointer_click_at(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, x: f32, y: f32) {
    ctx.input.pointer = Some((x, y));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(target, app);
    ctx.input.pointer = Some((x, y));
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(target, app);
}

fn tab_until(
    ctx: &mut Context,
    target: &mut Offscreen,
    app: &mut Harness,
    role: Role,
    label_contains: &str,
    max_tabs: usize,
) -> NodeId {
    for _ in 0..max_tabs {
        press_key(ctx, target, app, Key::Tab);
        let focused_id = ctx.accessibility().focus;
        if let Some(node) = node_of(ctx, focused_id)
            && node.role() == role
            && node_matches(&node, label_contains)
        {
            return focused_id;
        }
    }
    panic!("Tab did not reach role={role:?} matching {label_contains:?} in {max_tabs} presses");
}

fn average_luminance(target: &Offscreen) -> f64 {
    let snap = target.snapshot();
    assert!(!snap.pixels.is_empty(), "snapshot has no pixels");
    let sum: f64 = snap
        .pixels
        .iter()
        .map(|&pixel| {
            let r = ((pixel >> 16) & 0xff) as f64 / 255.0;
            let g = ((pixel >> 8) & 0xff) as f64 / 255.0;
            let b = (pixel & 0xff) as f64 / 255.0;
            0.2126 * r + 0.7152 * g + 0.0722 * b
        })
        .sum();
    sum / snap.pixels.len() as f64
}

fn settled_ctx(mut theme: Theme) -> Context {
    theme.motion = 0.0;
    Context::new(theme)
}

#[test]
fn snapshot_parses_empty_null_and_malformed_inputs_without_fake_data() {
    for raw in [
        json!({}),
        Value::Null,
        json!("bad"),
        json!({
            "tools": "oops",
            "tasks": 42,
            "alerts": null,
            "activity": {},
            "connected": "yes",
            "unread": -3,
            "coreMiB": -10,
            "_error": 123
        }),
    ] {
        let view = SnapshotView::parse(&raw);
        assert!(view.tools.is_empty());
        assert!(view.recent.is_empty());
        assert!(view.tasks.is_empty());
        assert!(view.alerts.is_empty());
        assert!(view.activity.is_empty());
        assert_eq!(view.connected, None);
        assert_eq!(view.unread, 0);
        assert_eq!(view.core_mib, None);
        assert_eq!(view.service_error, None);
    }
}

#[test]
fn snapshot_parses_optional_v2_fields_and_hides_zero_core_memory() {
    let view = SnapshotView::parse(&json!({
        "tools": [
            {
                "id": "custom",
                "title": "自定义工具",
                "state": "ready",
                "enabled": false,
                "icon": "shield-check"
            },
            {
                "id": "enabled-default",
                "title": "默认启用",
                "state": "ready",
                "icon": "  "
            }
        ],
        "tasks": [
            {
                "id": "t-locked",
                "title": "不可取消任务",
                "progress": 0.3,
                "state": "running",
                "cancellable": false
            },
            {
                "id": "t-override",
                "title": "显式可取消",
                "progress": 0.1,
                "state": "queued",
                "cancellable": true
            }
        ],
        "alerts": [
            { "title": "严重故障", "body": "服务崩溃", "tool": "custom", "level": "error" },
            { "title": "提醒", "body": "版本可更新", "level": "info" }
        ],
        "coreMiB": 0,
        "_error": "  守护进程未响应  "
    }));

    assert_eq!(view.tools[0].enabled, Some(false));
    assert!(!view.tools[0].is_enabled());
    assert_eq!(view.tools[0].icon.as_deref(), Some("shield-check"));
    assert_eq!(view.tools[1].enabled, None);
    assert!(view.tools[1].is_enabled());
    assert_eq!(view.tools[1].icon, None);

    let disabled_info = tool_status_for(&view.tools[0]);
    assert_eq!(disabled_info.label, "已禁用");
    assert!(!disabled_info.is_ready);
    assert!(!disabled_info.needs_attention);
    assert_eq!(view.ready_tool_count(), 1);

    assert!(!view.tasks[0].is_cancellable());
    assert!(view.tasks[1].is_cancellable());

    assert_eq!(view.alerts[0].level, "error");
    assert_eq!(view.alerts[1].level, "info");
    assert_eq!(view.highest_alert_tone(), Tone::Danger);

    assert_eq!(view.core_mib, None);
    assert_eq!(view.service_error.as_deref(), Some("守护进程未响应"));

    assert_eq!(SnapshotView::parse(&json!({ "coreMiB": 0.0 })).core_mib, None);
    assert_eq!(SnapshotView::parse(&json!({ "coreMiB": -5.0 })).core_mib, None);
    assert_eq!(SnapshotView::parse(&json!({ "coreMiB": 48.3 })).core_mib, Some(48.3));
    assert_eq!(format_core_memory(48.3), "48.3 MiB");
    assert_eq!(format_core_memory(128.4), "128 MiB");
}

#[test]
fn icon_hints_resolve_known_names_and_fall_back_safely() {
    assert_eq!(icon_from_name("terminal"), Some(IconName::Terminal));
    assert_eq!(icon_from_name("File-Text"), Some(IconName::FileText));
    assert_eq!(icon_from_name("sparkles"), Some(IconName::Sparkle));
    assert_eq!(icon_from_name("unknown_icon_xyz"), None);

    let view = SnapshotView::parse(&json!({
        "tools": [
            { "id": "t1", "title": "通知工具", "icon": "rocket" },
            { "id": "notify", "title": "提醒", "icon": "does-not-exist" }
        ]
    }));
    assert_eq!(resolve_tool_icon(&view.tools[0]), IconName::Rocket);
    assert_eq!(resolve_tool_icon(&view.tools[1]), IconName::Bell);
}

#[test]
fn alert_levels_map_tones_and_icons_honestly() {
    let err = alert_level("error");
    assert_eq!(err.tone, Tone::Danger);
    assert_eq!(err.label, "严重");
    assert_eq!(err.icon, IconName::Error);

    let warn = alert_level("警告");
    assert_eq!(warn.tone, Tone::Warning);
    assert_eq!(warn.label, "警告");
    assert_eq!(warn.icon, IconName::Warning);

    let info = alert_level("info");
    assert_eq!(info.tone, Tone::Accent);
    assert_eq!(info.label, "信息");
    assert_eq!(info.icon, IconName::Info);

    let ok = alert_level("resolved");
    assert_eq!(ok.tone, Tone::Success);
    assert_eq!(ok.label, "正常");
    assert_eq!(ok.icon, IconName::Success);

    let omitted = alert_level("");
    assert_eq!(omitted.tone, Tone::Warning);
    assert_eq!(omitted.label, "");
}

#[test]
fn snapshot_clamps_progress_deduplicates_tools_and_orders_quick_tools() {
    let view = SnapshotView::parse(&json!({
        "tools": [
            { "id": "alpha", "title": "Alpha", "state": "ready", "favorite": false },
            { "id": "ALPHA", "title": "Duplicate", "state": "error", "favorite": true },
            { "id": "beta", "title": "Beta", "state": "ready", "favorite": true },
            { "id": "gamma", "title": "Gamma", "state": "degraded", "favorite": false },
            { "id": "off", "title": "Off", "state": "ready", "favorite": true, "enabled": false }
        ],
        "recent": ["gamma", "beta", "unknown", "gamma"],
        "tasks": [
            { "id": "t1", "title": "Over", "progress": 2.5, "state": "running" },
            { "id": "t2", "title": "Under", "progress": -0.5, "state": "queued" }
        ],
        "coreMiB": 64.5
    }));

    assert_eq!(view.tools.len(), 4);
    assert_eq!(view.tasks[0].progress, 1.0);
    assert_eq!(view.tasks[1].progress, 0.0);
    assert_eq!(view.core_mib, Some(64.5));

    // Automatic ordering skips disabled tools.
    let quick: Vec<&str> = view
        .quick_tools(&[], 4)
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(quick, vec!["beta", "gamma", "alpha"]);

    // Explicit pins come first in pin order, skipping unknown ids.
    let pinned = vec![
        "missing".to_string(),
        "alpha".to_string(),
        "off".to_string(),
    ];
    let pinned_quick: Vec<&str> = view
        .quick_tools(&pinned, 4)
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(pinned_quick, vec!["alpha", "off", "beta", "gamma"]);

    let recent_sidebar: Vec<&str> = view
        .sidebar_recent_tools(5)
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(recent_sidebar, vec!["gamma"]);
}

#[test]
fn search_matcher_handles_case_separators_terms_and_ranking() {
    let view = SnapshotView::parse(&sample_snapshot());
    let paste = view.find_tool("paste-image").unwrap();
    let ime = view.find_tool("ime-manager").unwrap();

    assert_eq!(search_score("paste image", paste), Some(100));
    assert_eq!(search_score("PASTE", paste), Some(80));
    assert_eq!(search_score("markdown 本地", paste), Some(20));
    assert_eq!(search_score("paste nonexistent", paste), None);
    assert_eq!(search_score("输入法 部分异常", ime), Some(20));
}

#[test]
fn status_mappings_cover_english_and_chinese_states() {
    let ready = tool_status("ready");
    assert!(ready.is_ready);
    assert!(!ready.needs_attention);
    assert_eq!(ready.tone, Tone::Success);

    let degraded = tool_status("降级");
    assert!(degraded.needs_attention);
    assert_eq!(degraded.tone, Tone::Warning);

    let error = tool_status("error");
    assert!(error.needs_attention);
    assert_eq!(error.tone, Tone::Danger);

    let running = task_status("running");
    assert!(running.cancellable);
    assert!(running.is_active);

    let done = task_status("已完成");
    assert!(!done.cancellable);
    assert!(!done.is_active);
}

#[test]
fn themes_distinguish_light_and_dark_slate_cobalt_with_zero_default_motion() {
    let light = light_theme();
    let dark = dark_theme();
    assert!(!light.is_dark());
    assert!(dark.is_dark());
    assert_eq!(light.motion, 0.0);
    assert_eq!(dark.motion, 0.0);
    assert_ne!(light.background, dark.background);
    assert_ne!(light.surface, dark.surface);
}

#[test]
fn offscreen_renders_light_and_dark_system_appearance_without_idle_repaints() {
    let light = light_theme();
    let dark = dark_theme();

    let mut ctx = Context::new(light);
    ctx.set_themes(light, dark);
    ctx.set_appearance(Appearance::System);
    ctx.set_system_dark(false);

    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.frame(&mut target, &mut app);
    let light_lum = average_luminance(&target);

    // A second unchanged frame should not redraw (idle power discipline).
    let idle = ctx.frame(&mut target, &mut app);
    assert_eq!(idle.damaged, 0.0);

    ctx.set_system_dark(true);
    ctx.frame(&mut target, &mut app);
    let dark_lum = average_luminance(&target);

    assert!(
        light_lum > dark_lum + 0.35,
        "expected light theme brighter than dark theme: light={light_lum:.3}, dark={dark_lum:.3}"
    );
}

#[test]
fn offscreen_empty_snapshot_shows_honest_empty_states_and_hides_core_memory() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
    let mut app = Harness::new("home", json!({}));
    ctx.frame(&mut target, &mut app);

    assert!(has_text(&ctx, "当前没有正在执行的任务"));
    assert!(has_text(&ctx, "运行平稳，暂无待处理提醒"));
    assert!(has_text(&ctx, "暂无可用工具"));
    assert!(has_text(&ctx, "暂无最近动态"));
    assert!(has_text(&ctx, "状态未知"));
    assert!(!has_text(&ctx, "后台内存"));
    assert!(!has_text(&ctx, "—"));
    assert!(!has_text(&ctx, "剪贴板图片"));
}

#[test]
fn offscreen_hides_core_memory_when_zero_and_shows_when_positive() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();

    for zero_val in [json!(0), json!(0.0), Value::Null] {
        let mut app = Harness::new("home", json!({ "coreMiB": zero_val }));
        ctx.frame(&mut target, &mut app);
        assert!(!has_text(&ctx, "后台内存"));
    }

    let mut app = Harness::new("home", json!({ "coreMiB": 128.4 }));
    ctx.frame(&mut target, &mut app);
    assert!(has_text(&ctx, "后台内存"));
    assert!(has_text(&ctx, "128 MiB"));
}

#[test]
fn offscreen_surfaces_service_error_alert_and_connection_label() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();

    // Disconnected with _error.
    let mut app = Harness::new(
        "home",
        json!({
            "connected": false,
            "_error": "守护进程连接超时"
        }),
    );
    ctx.frame(&mut target, &mut app);
    let alert_id = find_node(&ctx, Role::Alert, "服务连接异常");
    let alert = node_of(&ctx, alert_id).unwrap();
    assert_eq!(alert.value(), Some("守护进程连接超时"));
    let header_status = find_node(&ctx, Role::Button, "服务未连接");
    assert_eq!(
        node_of(&ctx, header_status).unwrap().description(),
        Some("守护进程连接超时")
    );

    // Unknown connection state with _error reports error instead of "状态未知".
    app.snapshot = json!({ "_error": "管道握手失败" });
    ctx.frame(&mut target, &mut app);
    assert!(has_role_label(&ctx, Role::Button, "连接异常"));
    assert!(!has_text(&ctx, "状态未知"));

    // Connected with _error reports partial error accurately.
    app.snapshot = json!({
        "connected": true,
        "_error": "索引同步失败"
    });
    ctx.frame(&mut target, &mut app);
    assert!(has_role_label(&ctx, Role::Alert, "服务状态部分异常"));
    assert!(has_role_label(&ctx, Role::Button, "连接异常"));
}

#[test]
fn offscreen_respects_task_cancellable_override() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
    let mut app = Harness::new(
        "home",
        json!({
            "tasks": [
                {
                    "id": "locked",
                    "title": "关键备份",
                    "progress": 0.4,
                    "state": "running",
                    "cancellable": false
                },
                {
                    "id": "opt",
                    "title": "队列检查",
                    "progress": 0.1,
                    "state": "queued",
                    "cancellable": true
                }
            ]
        }),
    );
    ctx.frame(&mut target, &mut app);

    let locked_btn = find_node(&ctx, Role::Button, "取消任务 关键备份");
    assert!(node_of(&ctx, locked_btn).unwrap().is_disabled());
    assert!(!ctx.accessibility_action(ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: locked_btn,
        data: None,
    }));

    let opt_btn = find_node(&ctx, Role::Button, "取消任务 队列检查");
    assert!(!node_of(&ctx, opt_btn).unwrap().is_disabled());
    click_node(&mut ctx, &mut target, &mut app, opt_btn);
    assert_eq!(
        app.events.pop(),
        Some(("cancel".to_string(), json!({ "id": "opt" })))
    );

    // Progress meter exposes accessible numeric range.
    let meter_id = find_node(&ctx, Role::Meter, "关键备份 进度");
    let meter = node_of(&ctx, meter_id).unwrap();
    assert_eq!(meter.numeric_value(), Some(0.4));
}

#[test]
fn offscreen_disabled_tools_render_status_and_cannot_open_from_catalog_or_home() {
    let snapshot = json!({
        "tools": [
            {
                "id": "disabled-tool",
                "title": "禁用工具",
                "description": "当前已停用",
                "category": "系统",
                "state": "ready",
                "favorite": true,
                "enabled": false
            },
            {
                "id": "alpha",
                "title": "可用工具",
                "description": "正常工作",
                "category": "效率",
                "state": "ready",
                "favorite": false,
                "enabled": true
            }
        ]
    });

    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
    let mut app = Harness::new("tools", snapshot.clone());
    ctx.frame(&mut target, &mut app);

    assert!(has_text(&ctx, "已禁用"));
    let open_disabled = find_node(&ctx, Role::Button, "禁用工具（已禁用）");
    assert!(node_of(&ctx, open_disabled).unwrap().is_disabled());
    assert!(!ctx.accessibility_action(ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: open_disabled,
        data: None,
    }));

    // Star and pin remain enabled on disabled tools.
    let star_disabled = find_node(&ctx, Role::Button, "取消收藏 禁用工具");
    assert!(!node_of(&ctx, star_disabled).unwrap().is_disabled());
    let pin_disabled = find_node(&ctx, Role::Button, "固定 禁用工具 到工作台");
    assert!(!node_of(&ctx, pin_disabled).unwrap().is_disabled());

    // Ready filter excludes disabled tool.
    let ready_seg = find_node(&ctx, Role::RadioButton, "就绪");
    click_node(&mut ctx, &mut target, &mut app, ready_seg);
    assert!(has_role_label(&ctx, Role::Button, "打开 可用工具"));
    assert!(!has_text(&ctx, "当前已停用"));

    // On Home, unpinned disabled tool is omitted from quick actions.
    app.route = "home".to_string();
    ctx.frame(&mut target, &mut app);
    assert!(has_role_label(&ctx, Role::Button, "打开 可用工具"));
    assert!(!has_role_label(&ctx, Role::Button, "禁用工具（已禁用）"));

    // When explicitly pinned, it renders dimmed and disabled.
    app.workspace
        .set_pinned_quick_tools(["disabled-tool".to_string()]);
    ctx.frame(&mut target, &mut app);
    let tile = find_node(&ctx, Role::Button, "禁用工具（已禁用）");
    assert!(node_of(&ctx, tile).unwrap().is_disabled());
}

#[test]
fn offscreen_home_actions_emit_expected_events() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    // Assert panel cards actually have non-zero rendered bounds (regression guard against clip collapse).
    for (role, label) in [
        (Role::Button, "取消任务 同步工具索引"),
        (Role::Button, "输入法监听降级"),
        (Role::Button, "已导出 3 张剪贴板图片"),
        (Role::Button, "打开 剪贴板图片"),
    ] {
        let id = find_node(&ctx, role, label);
        let bounds = node_of(&ctx, id).unwrap().bounds().expect("node must have bounds");
        let h = bounds.y1 - bounds.y0;
        assert!(h >= 20.0, "expected visible height for {label}, got {h}");
    }

    let cancel_btn = find_node(&ctx, Role::Button, "取消任务 同步工具索引");
    click_node(&mut ctx, &mut target, &mut app, cancel_btn);
    assert_eq!(
        app.events.pop(),
        Some(("cancel".to_string(), json!({ "id": "sync-index" })))
    );

    let alert_row = find_node(&ctx, Role::Button, "输入法监听降级");
    click_node(&mut ctx, &mut target, &mut app, alert_row);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "ime-manager" })))
    );

    let quick_tile = find_node(&ctx, Role::Button, "打开 剪贴板图片");
    click_node(&mut ctx, &mut target, &mut app, quick_tile);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "paste-image" })))
    );

    let palette_btn = find_node(&ctx, Role::Button, "打开快捷搜索");
    click_node(&mut ctx, &mut target, &mut app, palette_btn);
    assert_eq!(app.events.pop(), Some(("palette".to_string(), json!({}))));
}

#[test]
fn offscreen_keyboard_tab_traversal_and_enter_space_activation_on_home() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    // Tab to command palette trigger and activate with Enter.
    tab_until(&mut ctx, &mut target, &mut app, Role::Button, "打开快捷搜索", 20);
    press_key(&mut ctx, &mut target, &mut app, Key::Enter);
    assert_eq!(app.events.pop(), Some(("palette".to_string(), json!({}))));

    // Tab to quick action tile and activate with Space.
    tab_until(&mut ctx, &mut target, &mut app, Role::Button, "打开 剪贴板图片", 25);
    press_key(&mut ctx, &mut target, &mut app, Key::Space);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "paste-image" })))
    );

    // Tab to alert row and activate with Enter.
    tab_until(&mut ctx, &mut target, &mut app, Role::Button, "输入法监听降级", 25);
    press_key(&mut ctx, &mut target, &mut app, Key::Enter);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "ime-manager" })))
    );

    // Shift+Tab moves focus backward reliably.
    let alert_id = ctx.accessibility().focus;
    press_shift_tab(&mut ctx, &mut target, &mut app);
    assert_ne!(ctx.accessibility().focus, alert_id);

    // Tab to status bar unread link and activate with Enter.
    tab_until(&mut ctx, &mut target, &mut app, Role::Link, "5 条未读", 25);
    press_key(&mut ctx, &mut target, &mut app, Key::Enter);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "notifications" })))
    );
}

#[test]
fn offscreen_catalog_supports_favorite_open_search_and_filter() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
    let mut app = Harness::new("tools", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    // Toggle favorite on non-favorite tool.
    let star = find_node(&ctx, Role::Button, "收藏 输入法管理");
    assert_eq!(node_of(&ctx, star).unwrap().toggled(), Some(Toggled::False));
    click_node(&mut ctx, &mut target, &mut app, star);
    assert_eq!(
        app.events.pop(),
        Some(("favorite".to_string(), json!({ "id": "ime-manager" })))
    );

    // Open tool from catalog row button.
    let open = find_node(&ctx, Role::Button, "打开 文件传输");
    click_node(&mut ctx, &mut target, &mut app, open);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "file-transfer" })))
    );

    // Filter with search box via AccessKit SetValue.
    let search_input = find_node(&ctx, Role::TextInput, "搜索工具");
    assert!(ctx.accessibility_action(ActionRequest {
        action: Action::SetValue,
        target_tree: TreeId::ROOT,
        target_node: search_input,
        data: Some(ActionData::Value("远程通知".into())),
    }));
    ctx.frame(&mut target, &mut app);
    assert!(has_role_label(&ctx, Role::Button, "打开 远程通知"));
    assert!(!has_role_label(&ctx, Role::Button, "打开 剪贴板图片"));

    // Reset query and switch filter to favorites.
    let search_input = find_node(&ctx, Role::TextInput, "搜索工具");
    assert!(ctx.accessibility_action(ActionRequest {
        action: Action::SetValue,
        target_tree: TreeId::ROOT,
        target_node: search_input,
        data: Some(ActionData::Value("".into())),
    }));
    ctx.frame(&mut target, &mut app);

    let fav_segment = find_node(&ctx, Role::RadioButton, "收藏");
    click_node(&mut ctx, &mut target, &mut app, fav_segment);
    assert!(has_role_label(&ctx, Role::Button, "打开 剪贴板图片"));
    assert!(!has_role_label(&ctx, Role::Button, "打开 远程通知"));

    // Switch filter to attention tools.
    let attention_segment = find_node(&ctx, Role::RadioButton, "需关注");
    click_node(&mut ctx, &mut target, &mut app, attention_segment);
    assert!(has_role_label(&ctx, Role::Button, "打开 输入法管理"));
    assert!(has_role_label(&ctx, Role::Button, "打开 文件传输"));
    assert!(!has_role_label(&ctx, Role::Button, "打开 剪贴板图片"));

    // Switch back to all, then filter by category toggle chip.
    let all_segment = find_node(&ctx, Role::RadioButton, "全部");
    click_node(&mut ctx, &mut target, &mut app, all_segment);
    let collab_chip = find_node_exact(&ctx, Role::Button, "协作");
    assert_eq!(
        node_of(&ctx, collab_chip).unwrap().toggled(),
        Some(Toggled::False)
    );
    click_node(&mut ctx, &mut target, &mut app, collab_chip);
    let collab_chip = find_node_exact(&ctx, Role::Button, "协作");
    assert_eq!(
        node_of(&ctx, collab_chip).unwrap().toggled(),
        Some(Toggled::True)
    );
    assert!(has_role_label(&ctx, Role::Button, "打开 远程通知"));
    assert!(has_role_label(&ctx, Role::Button, "打开 文件传输"));
    assert!(!has_role_label(&ctx, Role::Button, "打开 剪贴板图片"));

    // Unmatched search shows empty state with clear button.
    let search_input = find_node(&ctx, Role::TextInput, "搜索工具");
    assert!(ctx.accessibility_action(ActionRequest {
        action: Action::SetValue,
        target_tree: TreeId::ROOT,
        target_node: search_input,
        data: Some(ActionData::Value("不存在的工具xyz".into())),
    }));
    ctx.frame(&mut target, &mut app);
    assert!(has_text(&ctx, "未找到匹配的工具"));
    let clear = find_node(&ctx, Role::Button, "清除筛选");
    click_node(&mut ctx, &mut target, &mut app, clear);
    assert!(has_role_label(&ctx, Role::Button, "打开 剪贴板图片"));
    assert!(has_role_label(&ctx, Role::Button, "打开 远程通知"));
}

#[test]
fn offscreen_catalog_star_and_pin_never_trigger_row_activation() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
    let mut app = Harness::new("tools", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    let star_id = find_node(&ctx, Role::Button, "收藏 输入法管理");
    let pin_id = find_node(&ctx, Role::Button, "固定 输入法管理 到工作台");
    let star_rect = node_of(&ctx, star_id).unwrap().bounds().unwrap();
    let pin_rect = node_of(&ctx, pin_id).unwrap().bounds().unwrap();

    // Pointer click on star emits only favorite, never navigate.
    pointer_click_at(
        &mut ctx,
        &mut target,
        &mut app,
        ((star_rect.x0 + star_rect.x1) * 0.5) as f32,
        ((star_rect.y0 + star_rect.y1) * 0.5) as f32,
    );
    assert_eq!(
        app.events,
        vec![("favorite".to_string(), json!({ "id": "ime-manager" }))]
    );
    app.events.clear();

    // Pointer click on pin toggles local pin only, emitting no navigate or favorite.
    pointer_click_at(
        &mut ctx,
        &mut target,
        &mut app,
        ((pin_rect.x0 + pin_rect.x1) * 0.5) as f32,
        ((pin_rect.y0 + pin_rect.y1) * 0.5) as f32,
    );
    assert!(app.events.is_empty());
    assert_eq!(
        app.workspace.pinned_quick_tools(),
        &["ime-manager".to_string()]
    );

    // Pointer click in the gap between star and pin does not activate the row.
    pointer_click_at(
        &mut ctx,
        &mut target,
        &mut app,
        ((star_rect.x1 + pin_rect.x0) * 0.5) as f32,
        ((star_rect.y0 + star_rect.y1) * 0.5) as f32,
    );
    assert!(app.events.is_empty());

    // Keyboard Space/Enter on focused star emits only favorite.
    focus_node(&mut ctx, &mut target, &mut app, star_id);
    press_key(&mut ctx, &mut target, &mut app, Key::Space);
    assert_eq!(
        app.events,
        vec![("favorite".to_string(), json!({ "id": "ime-manager" }))]
    );
    app.events.clear();

    // Keyboard Enter on focused pin unpins without emitting navigate.
    let pin_id = find_node(&ctx, Role::Button, "取消固定 输入法管理 到工作台");
    focus_node(&mut ctx, &mut target, &mut app, pin_id);
    press_key(&mut ctx, &mut target, &mut app, Key::Enter);
    assert!(app.events.is_empty());
    assert!(app.workspace.pinned_quick_tools().is_empty());
}

#[test]
fn offscreen_catalog_keyboard_navigation_search_submit_and_escape_clear() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
    let mut app = Harness::new("tools", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    // Cmd/Ctrl+F focuses search input directly.
    ctx.input.push_shortcut(Shortcut::command('f'));
    ctx.frame(&mut target, &mut app);
    let search_id = find_node(&ctx, Role::TextInput, "搜索工具");
    assert_eq!(ctx.accessibility().focus, search_id);

    // Typing query + Enter opens the top matching enabled tool.
    assert!(ctx.accessibility_action(ActionRequest {
        action: Action::SetValue,
        target_tree: TreeId::ROOT,
        target_node: search_id,
        data: Some(ActionData::Value("文件传输".into())),
    }));
    ctx.frame(&mut target, &mut app);
    press_key(&mut ctx, &mut target, &mut app, Key::Enter);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "file-transfer" })))
    );

    // Escape clears active search query.
    press_key(&mut ctx, &mut target, &mut app, Key::Escape);
    assert!(has_role_label(&ctx, Role::Button, "打开 剪贴板图片"));

    // Keyboard Space activates category toggle chip via Tab traversal.
    let chip_id = tab_until(&mut ctx, &mut target, &mut app, Role::Button, "协作", 20);
    assert_eq!(node_of(&ctx, chip_id).unwrap().toggled(), Some(Toggled::False));
    press_key(&mut ctx, &mut target, &mut app, Key::Space);
    assert!(has_role_label(&ctx, Role::Button, "打开 远程通知"));
    assert!(!has_role_label(&ctx, Role::Button, "打开 剪贴板图片"));

    // Tab reaches the row entry button and Enter activates navigation.
    tab_until(&mut ctx, &mut target, &mut app, Role::Button, "远程通知，", 20);
    press_key(&mut ctx, &mut target, &mut app, Key::Enter);
    assert_eq!(
        app.events.pop(),
        Some((
            "navigate".to_string(),
            json!({ "id": "remote-notifications" })
        ))
    );
}

#[test]
fn offscreen_configurable_quick_action_pins_persist_and_reset() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
    let mut app = Harness::new("tools", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    // Pin file-transfer from catalog.
    let pin = find_node(&ctx, Role::Button, "固定 文件传输 到工作台");
    click_node(&mut ctx, &mut target, &mut app, pin);
    assert_eq!(
        app.workspace.pinned_quick_tools(),
        &["file-transfer".to_string()]
    );

    // Switch to home: pinned tool appears first and "恢复默认" is visible.
    app.route = "home".to_string();
    ctx.frame(&mut target, &mut app);
    let reset_btn = find_node(&ctx, Role::Button, "恢复默认");
    let first_quick_x = node_of(&ctx, find_node(&ctx, Role::Button, "打开 文件传输"))
        .unwrap()
        .bounds()
        .unwrap()
        .x0;
    let second_quick_x = node_of(&ctx, find_node(&ctx, Role::Button, "打开 剪贴板图片"))
        .unwrap()
        .bounds()
        .unwrap()
        .x0;
    assert!(first_quick_x < second_quick_x);

    // Reset restores default ordering and hides reset button.
    click_node(&mut ctx, &mut target, &mut app, reset_btn);
    assert!(app.workspace.pinned_quick_tools().is_empty());
    assert!(!has_role_label(&ctx, Role::Button, "恢复默认"));
}

#[test]
fn offscreen_status_bar_and_activity_links_emit_navigate() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    let unread_link = find_node(&ctx, Role::Link, "5 条未读");
    click_node(&mut ctx, &mut target, &mut app, unread_link);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "notifications" })))
    );

    let task_link = find_node(&ctx, Role::Link, "1 项任务进行中");
    click_node(&mut ctx, &mut target, &mut app, task_link);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "home" })))
    );

    let activity_btn = find_node(&ctx, Role::Button, "已导出 3 张剪贴板图片");
    click_node(&mut ctx, &mut target, &mut app, activity_btn);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "paste-image" })))
    );
    assert!(!has_role_label(&ctx, Role::Button, "配置备份已完成"));
}

#[test]
fn offscreen_sidebar_semantics_current_page_and_collapse_toggle() {
    let mut ctx = settled_ctx(dark_theme());
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    // Primary navigation landmark exists.
    let _nav = find_node_exact(&ctx, Role::Navigation, "主导航");

    // Current route carries AriaCurrent::Page.
    let home_link = find_node(&ctx, Role::Link, "工作台");
    assert_eq!(
        node_of(&ctx, home_link).unwrap().aria_current(),
        Some(AriaCurrent::Page)
    );
    let notifications = find_node(&ctx, Role::Link, "通知中心");
    assert_eq!(node_of(&ctx, notifications).unwrap().aria_current(), None);
    assert_eq!(
        node_of(&ctx, notifications).unwrap().description(),
        Some("5")
    );

    // Keyboard focus + Enter navigates from sidebar.
    focus_node(&mut ctx, &mut target, &mut app, notifications);
    press_key(&mut ctx, &mut target, &mut app, Key::Enter);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "notifications" })))
    );

    // Switching route moves AriaCurrent::Page to the new link.
    app.route = "notifications".to_string();
    ctx.frame(&mut target, &mut app);
    let notifications = find_node(&ctx, Role::Link, "通知中心");
    assert_eq!(
        node_of(&ctx, notifications).unwrap().aria_current(),
        Some(AriaCurrent::Page)
    );
    let home_link = find_node(&ctx, Role::Link, "工作台");
    assert_eq!(node_of(&ctx, home_link).unwrap().aria_current(), None);

    let system = find_node(&ctx, Role::Link, "系统状态");
    click_node(&mut ctx, &mut target, &mut app, system);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "system" })))
    );

    let settings = find_node(&ctx, Role::Link, "设置");
    click_node(&mut ctx, &mut target, &mut app, settings);
    assert_eq!(
        app.events.pop(),
        Some(("navigate".to_string(), json!({ "id": "settings" })))
    );

    let recent_tool = find_node(&ctx, Role::Link, "远程通知");
    click_node(&mut ctx, &mut target, &mut app, recent_tool);
    assert_eq!(
        app.events.pop(),
        Some((
            "navigate".to_string(),
            json!({ "id": "remote-notifications" })
        ))
    );

    // Collapse sidebar and verify AriaCurrent::Page + accessible label stay intact.
    assert!(!app.workspace.sidebar_collapsed(1120.0));
    let before = target.snapshot().pixels.clone();
    let collapse = find_node(&ctx, Role::Button, "收起侧栏");
    click_node(&mut ctx, &mut target, &mut app, collapse);
    assert!(app.workspace.sidebar_collapsed(1120.0));
    assert!(has_text(&ctx, "展开侧栏"));
    let collapsed_notifications = find_node(&ctx, Role::Link, "通知中心 (5)");
    assert_eq!(
        node_of(&ctx, collapsed_notifications).unwrap().aria_current(),
        Some(AriaCurrent::Page)
    );
    assert_ne!(before, target.snapshot().pixels);
}

#[test]
fn offscreen_delegated_routes_call_render_page_and_keep_breadcrumb() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();

    for route in ["notifications", "settings", "system", "paste-image"] {
        let mut app = Harness::new(route, sample_snapshot());
        app.delegated_label = format!("页面-{route}");
        ctx.frame(&mut target, &mut app);
        assert!(app.delegated_calls >= 1);
        assert!(has_text(&ctx, &format!("页面-{route}")));

        if route == "paste-image" {
            let back = find_breadcrumb_link(&ctx, "全部工具");
            click_node(&mut ctx, &mut target, &mut app, back);
            assert_eq!(
                app.events.pop(),
                Some(("navigate".to_string(), json!({ "id": "tools" })))
            );
        }
    }
}

#[test]
fn offscreen_command_k_shortcut_emits_palette() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    ctx.input.push_shortcut(Shortcut::command('k'));
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.events.pop(), Some(("palette".to_string(), json!({}))));
}

#[test]
fn offscreen_small_screen_720x500_layout_has_no_overflow_or_zero_bounds() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(720.0, 500.0, 1.0).unwrap();

    for route in ["home", "tools", "paste-image"] {
        let mut app = Harness::new(route, sample_snapshot());
        ctx.frame(&mut target, &mut app);
        assert!(app.workspace.sidebar_collapsed(720.0));

        let tree = ctx.accessibility();
        for (_, node) in &tree.nodes {
            if !matches!(node.role(), Role::Button | Role::Link | Role::TextInput) {
                continue;
            }
            let bounds = node.bounds().expect("interactive node must have bounds");
            assert!(
                bounds.x0 >= -1.0 && bounds.x1 <= 721.0,
                "route {route} interactive node {:?} ({:?}) overflowed horizontally: {bounds:?}",
                node.role(),
                node.label()
            );
            assert!(
                bounds.y1 - bounds.y0 >= 16.0,
                "route {route} interactive node {:?} ({:?}) collapsed vertically: {bounds:?}",
                node.role(),
                node.label()
            );
        }

        let idle = ctx.frame(&mut target, &mut app);
        assert_eq!(idle.damaged, 0.0);
    }
}

#[test]
fn offscreen_text_scaling_and_chinese_text_render_cleanly() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1024.0, 720.0, 2.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.set_text_scale(TextScale::Fixed(1.0));
    ctx.frame(&mut target, &mut app);
    let base_link_h = {
        let id = find_node(&ctx, Role::Link, "工作台");
        let b = node_of(&ctx, id).unwrap().bounds().unwrap();
        b.y1 - b.y0
    };

    ctx.set_text_scale(TextScale::Fixed(1.5));
    ctx.frame(&mut target, &mut app);
    let scaled_link_h = {
        let id = find_node(&ctx, Role::Link, "工作台");
        let b = node_of(&ctx, id).unwrap().bounds().unwrap();
        b.y1 - b.y0
    };
    assert!(
        scaled_link_h > base_link_h,
        "expected scaled sidebar item taller: base={base_link_h}, scaled={scaled_link_h}"
    );
    let idle = ctx.frame(&mut target, &mut app);
    assert_eq!(idle.damaged, 0.0);

    // Also render tool catalog at 720x500 with 1.25x text scale.
    let mut narrow_target = Offscreen::new(720.0, 500.0, 1.0).unwrap();
    app.route = "tools".to_string();
    ctx.set_text_scale(TextScale::Fixed(1.25));
    ctx.frame(&mut narrow_target, &mut app);
    assert!(has_text(&ctx, "剪贴板图片"));
    assert!(has_text(&ctx, "输入法管理"));
    let idle = ctx.frame(&mut narrow_target, &mut app);
    assert_eq!(idle.damaged, 0.0);
}

#[test]
fn offscreen_responsive_sizes_and_hidpi_render_without_panic() {
    for (w, h, scale, expected_auto_collapsed) in [
        (1280.0, 800.0, 1.0, false),
        (960.0, 640.0, 2.0, false),
        (720.0, 500.0, 1.0, true),
        (520.0, 460.0, 1.0, true),
    ] {
        let mut ctx = settled_ctx(light_theme());
        let mut target = Offscreen::new(w, h, scale).unwrap();
        let mut app = Harness::new("home", sample_snapshot());
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.workspace.sidebar_collapsed(w), expected_auto_collapsed);
        assert_eq!(
            (target.snapshot().width, target.snapshot().height),
            ((w * scale) as u32, (h * scale) as u32)
        );
    }
}

#[test]
fn builtin_group_destinations_match_snapshot_titles_and_gate_ddns_to_windows() {
    let empty = SnapshotView::default();

    for is_windows in [false, true] {
        let notif: Vec<_> = group_destinations(NavGroup::Notifications, is_windows).collect();
        let notif_ids: Vec<&str> = notif.iter().map(|d| d.id).collect();
        assert_eq!(notif_ids, vec!["activity", "logs", "diagnostics"]);
        for dest in &notif {
            assert!(!is_tool_route(dest.id), "{} must be a builtin route", dest.id);
            assert_eq!(dest.label, route_display_title(dest.id, &empty));
            assert_eq!(
                active_group_destination(NavGroup::Notifications, dest.id, is_windows)
                    .map(|d| d.id),
                Some(dest.id)
            );
        }
        assert_eq!(
            group_tooltip(NavGroup::Notifications, is_windows),
            "活动记录、运行日志、系统检测"
        );
        assert_eq!(
            active_group_destination(NavGroup::Notifications, "notifications", is_windows),
            None
        );

        let sys: Vec<_> = group_destinations(NavGroup::System, is_windows).collect();
        let sys_ids: Vec<&str> = sys.iter().map(|d| d.id).collect();
        if is_windows {
            assert_eq!(
                sys_ids,
                vec![
                    "services",
                    "modules",
                    "permissions",
                    "packages",
                    "settings",
                    "shortcuts",
                    "ddns",
                ]
            );
            assert!(group_tooltip(NavGroup::System, true).contains("动态域名解析"));
            assert_eq!(
                active_group_destination(NavGroup::System, "ddns", true).map(|d| d.id),
                Some("ddns")
            );
        } else {
            assert_eq!(
                sys_ids,
                vec![
                    "services",
                    "modules",
                    "permissions",
                    "packages",
                    "settings",
                    "shortcuts",
                ]
            );
            assert!(!group_tooltip(NavGroup::System, false).contains("动态域名解析"));
            assert_eq!(
                active_group_destination(NavGroup::System, "ddns", false),
                None
            );
        }
        for dest in &sys {
            assert!(!is_tool_route(dest.id), "{} must be a builtin route", dest.id);
            assert_eq!(dest.label, route_display_title(dest.id, &empty));
            let expected = (dest.id != "settings").then_some(dest.id);
            assert_eq!(
                active_group_destination(NavGroup::System, dest.id, is_windows).map(|d| d.id),
                expected
            );
        }
        assert_eq!(
            active_group_destination(NavGroup::System, "system", is_windows),
            None
        );
    }
}

#[test]
fn offscreen_notifications_dropdown_navigates_and_marks_active_subroute() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    let trigger = find_node_exact(&ctx, Role::Button, "通知与记录");
    assert_eq!(
        node_of(&ctx, trigger).unwrap().description(),
        Some("活动记录、运行日志、系统检测")
    );

    for (id, label) in [
        ("activity", "活动记录"),
        ("logs", "运行日志"),
        ("diagnostics", "系统检测"),
    ] {
        let trigger = find_node_exact(&ctx, Role::Button, "通知与记录");
        click_node(&mut ctx, &mut target, &mut app, trigger);
        assert!(ctx.accessibility().nodes.iter().any(|(_, n)| n.role() == Role::Menu));

        let item = find_node_exact(&ctx, Role::MenuItem, label);
        click_node(&mut ctx, &mut target, &mut app, item);
        assert_eq!(app.events.pop(), Some(("navigate".to_string(), json!({ "id": id }))));
        assert!(!ctx.accessibility().nodes.iter().any(|(_, n)| n.role() == Role::Menu));

        app.route = id.to_string();
        app.delegated_label = format!("页面-{id}");
        ctx.frame(&mut target, &mut app);

        assert!(has_text(&ctx, &format!("页面-{id}")));
        assert!(has_text(&ctx, label));
        // Builtin sub-routes must not render a second breadcrumb Navigation landmark.
        assert_eq!(
            ctx.accessibility()
                .nodes
                .iter()
                .filter(|(_, n)| n.role() == Role::Navigation)
                .count(),
            1
        );
        let notifications_link = find_node(&ctx, Role::Link, "通知中心");
        assert_eq!(node_of(&ctx, notifications_link).unwrap().aria_current(), None);

        let active_trigger = find_node_exact(&ctx, Role::Button, "通知与记录");
        let expected_desc = format!("当前：{label}");
        assert_eq!(
            node_of(&ctx, active_trigger).unwrap().description(),
            Some(expected_desc.as_str())
        );

        // Reopening highlights the current page item without converting it to a checkbox.
        click_node(&mut ctx, &mut target, &mut app, active_trigger);
        let active_item = find_node_exact(&ctx, Role::MenuItem, label);
        assert_eq!(node_of(&ctx, active_item).unwrap().description(), Some("当前页面"));
        press_key(&mut ctx, &mut target, &mut app, Key::Escape);
        assert!(!ctx.accessibility().nodes.iter().any(|(_, n)| n.role() == Role::Menu));
    }
}

#[test]
fn offscreen_system_dropdown_navigates_and_gates_ddns_by_platform() {
    let mut ctx = settled_ctx(dark_theme());
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    let mut expected: Vec<(&str, &str)> = vec![
        ("services", "后台服务"),
        ("modules", "功能组件"),
        ("permissions", "权限记录"),
        ("packages", "更新与安装包"),
        ("settings", "设置"),
        ("shortcuts", "快捷键"),
    ];
    if cfg!(windows) {
        expected.push(("ddns", "动态域名解析"));
    }

    let trigger = find_node_exact(&ctx, Role::Button, "系统管理");
    click_node(&mut ctx, &mut target, &mut app, trigger);
    assert_eq!(
        has_role_label(&ctx, Role::MenuItem, "动态域名解析"),
        cfg!(windows)
    );
    press_key(&mut ctx, &mut target, &mut app, Key::Escape);

    for (id, label) in expected {
        let trigger = find_node_exact(&ctx, Role::Button, "系统管理");
        click_node(&mut ctx, &mut target, &mut app, trigger);
        let item = find_node_exact(&ctx, Role::MenuItem, label);
        click_node(&mut ctx, &mut target, &mut app, item);
        assert_eq!(app.events.pop(), Some(("navigate".to_string(), json!({ "id": id }))));
        assert!(!ctx.accessibility().nodes.iter().any(|(_, n)| n.role() == Role::Menu));

        app.route = id.to_string();
        app.delegated_label = format!("页面-{id}");
        ctx.frame(&mut target, &mut app);

        assert!(has_text(&ctx, &format!("页面-{id}")));
        assert_eq!(
            ctx.accessibility()
                .nodes
                .iter()
                .filter(|(_, n)| n.role() == Role::Navigation)
                .count(),
            1
        );

        let trigger = find_node_exact(&ctx, Role::Button, "系统管理");
        if id == "settings" {
            let settings_link = find_node(&ctx, Role::Link, "设置");
            assert_eq!(
                node_of(&ctx, settings_link).unwrap().aria_current(),
                Some(AriaCurrent::Page)
            );
            assert_eq!(
                node_of(&ctx, trigger).unwrap().description(),
                Some(group_tooltip(NavGroup::System, cfg!(windows)).as_str())
            );
        } else {
            let expected_desc = format!("当前：{label}");
            assert_eq!(
                node_of(&ctx, trigger).unwrap().description(),
                Some(expected_desc.as_str())
            );
        }

        click_node(&mut ctx, &mut target, &mut app, trigger);
        let active_item = find_node_exact(&ctx, Role::MenuItem, label);
        assert_eq!(node_of(&ctx, active_item).unwrap().description(), Some("当前页面"));
        press_key(&mut ctx, &mut target, &mut app, Key::Escape);
    }
}

#[test]
fn offscreen_dropdown_keyboard_open_escape_and_outside_click() {
    let mut ctx = settled_ctx(light_theme());
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
    let mut app = Harness::new("home", sample_snapshot());
    ctx.frame(&mut target, &mut app);

    let trigger = find_node_exact(&ctx, Role::Button, "通知与记录");
    focus_node(&mut ctx, &mut target, &mut app, trigger);
    press_key(&mut ctx, &mut target, &mut app, Key::Enter);
    assert!(has_role_label(&ctx, Role::MenuItem, "活动记录"));

    // Escape closes the dropdown and returns focus to its trigger.
    press_key(&mut ctx, &mut target, &mut app, Key::Escape);
    assert!(!ctx.accessibility().nodes.iter().any(|(_, n)| n.role() == Role::Menu));
    assert_eq!(ctx.accessibility().focus, trigger);

    // Space reopens the dropdown; clicking outside closes it.
    press_key(&mut ctx, &mut target, &mut app, Key::Space);
    assert!(has_role_label(&ctx, Role::MenuItem, "运行日志"));
    let home_rect = node_of(&ctx, find_node(&ctx, Role::Link, "工作台"))
        .unwrap()
        .bounds()
        .unwrap();
    pointer_click_at(
        &mut ctx,
        &mut target,
        &mut app,
        ((home_rect.x0 + home_rect.x1) * 0.5) as f32,
        ((home_rect.y0 + home_rect.y1) * 0.5) as f32,
    );
    assert!(!ctx.accessibility().nodes.iter().any(|(_, n)| n.role() == Role::Menu));
}

#[test]
fn offscreen_compact_collapsed_dropdowns_fit_narrow_and_short_windows() {
    for (w, h) in [(720.0, 500.0), (520.0, 460.0)] {
        let mut ctx = settled_ctx(light_theme());
        let mut target = Offscreen::new(w, h, 1.0).unwrap();
        let mut app = Harness::new("home", sample_snapshot());
        ctx.frame(&mut target, &mut app);
        assert!(app.workspace.sidebar_collapsed(w));

        // Favorites and recent stay reachable in the collapsed rail.
        assert!(has_role_label(&ctx, Role::Link, "剪贴板图片"));
        assert!(has_role_label(&ctx, Role::Link, "远程通知"));

        for (group_label, target_label, target_id) in [
            ("通知与记录", "系统检测", "diagnostics"),
            ("系统管理", "快捷键", "shortcuts"),
        ] {
            let trigger = find_node_exact(&ctx, Role::Button, group_label);
            let trigger_bounds = node_of(&ctx, trigger).unwrap().bounds().unwrap();
            assert!(
                trigger_bounds.x0 >= -1.0
                    && trigger_bounds.x1 <= f64::from(w) + 1.0
                    && trigger_bounds.y0 >= -1.0
                    && trigger_bounds.y1 <= f64::from(h) + 1.0
                    && trigger_bounds.y1 - trigger_bounds.y0 >= 16.0,
                "{w}x{h} trigger {group_label} out of bounds: {trigger_bounds:?}"
            );

            click_node(&mut ctx, &mut target, &mut app, trigger);
            let tree = ctx.accessibility();
            for (_, node) in &tree.nodes {
                if !matches!(node.role(), Role::Menu | Role::MenuItem) {
                    continue;
                }
                let b = node.bounds().expect("menu node must have bounds");
                assert!(
                    b.x0 >= -1.0 && b.x1 <= f64::from(w) + 1.0 && b.y0 >= -1.0 && b.y1 <= f64::from(h) + 1.0,
                    "{w}x{h} {group_label} {:?} ({:?}) overflowed: {b:?}",
                    node.role(),
                    node.label()
                );
                assert!(
                    b.y1 - b.y0 >= 16.0,
                    "{w}x{h} {group_label} {:?} ({:?}) collapsed vertically: {b:?}",
                    node.role(),
                    node.label()
                );
            }

            let item = find_node_exact(&ctx, Role::MenuItem, target_label);
            click_node(&mut ctx, &mut target, &mut app, item);
            assert_eq!(
                app.events.pop(),
                Some(("navigate".to_string(), json!({ "id": target_id })))
            );
            assert!(!ctx.accessibility().nodes.iter().any(|(_, n)| n.role() == Role::Menu));
        }

        let idle = ctx.frame(&mut target, &mut app);
        assert_eq!(idle.damaged, 0.0);
    }
}
