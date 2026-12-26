//! Offscreen rendering and interaction tests for `mpt-activity`.

use cpui::accesskit::{Action, ActionData, ActionRequest, NodeId, Role, TreeId};
use cpui::{App, BaseColor, Color, Context, FrameOutput, Key, Offscreen, Shortcut, Theme, Ui};
use mpt_activity::Page;
use serde_json::{Value, json};

struct Harness {
    page: Page,
    snapshot: Value,
    commands: Vec<(String, Value)>,
}

impl Harness {
    fn new(snapshot: Value) -> Self {
        Self {
            page: Page::default(),
            snapshot,
            commands: Vec::new(),
        }
    }
}

impl App for Harness {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some(cmd) = self.page.show(ui, &self.snapshot) {
            self.commands.push(cmd);
        }
    }
}

/// Disables transition durations so dialogs and controls settle immediately in headless tests.
fn slate_theme(dark: bool) -> Theme {
    let base = if dark { Theme::dark() } else { Theme::light() };
    Theme {
        motion: 0.0,
        ..base
            .with_base_color(BaseColor::Slate)
            .with_accent(Color::hex(if dark { 0x3b82f6 } else { 0x2563eb }))
    }
}

fn render_once(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness) -> FrameOutput {
    ctx.frame(target, app)
}

fn find_node(ctx: &Context, role: Role, label: &str) -> NodeId {
    let tree = ctx.accessibility();
    tree.nodes
        .iter()
        .find(|(_, node)| node.role() == role && node.label() == Some(label))
        .map(|(id, _)| *id)
        .unwrap_or_else(|| panic!("node ({role:?}) not found in access tree: {label}"))
}

fn find_node_prefix(ctx: &Context, role: Role, prefix: &str) -> NodeId {
    let tree = ctx.accessibility();
    tree.nodes
        .iter()
        .find(|(_, node)| {
            node.role() == role && node.label().is_some_and(|l| l.starts_with(prefix))
        })
        .map(|(id, _)| *id)
        .unwrap_or_else(|| panic!("node ({role:?}) with prefix not found: {prefix}"))
}

fn find_button(ctx: &Context, label: &str) -> NodeId {
    find_node(ctx, Role::Button, label)
}

fn find_role_with_text(ctx: &Context, role: Role, needle: &str) -> bool {
    let tree = ctx.accessibility();
    tree.nodes.iter().any(|(_, node)| {
        node.role() == role
            && (node.label().is_some_and(|s| s.contains(needle))
                || node.value().is_some_and(|s| s.contains(needle)))
    })
}

fn count_buttons_with_prefix(ctx: &Context, prefix: &str) -> usize {
    ctx.accessibility()
        .nodes
        .iter()
        .filter(|(_, node)| {
            node.role() == Role::Button && node.label().is_some_and(|l| l.starts_with(prefix))
        })
        .count()
}

fn click_node(
    ctx: &mut Context,
    target: &mut Offscreen,
    app: &mut Harness,
    node_id: NodeId,
    label: &str,
) -> FrameOutput {
    let accepted = ctx.accessibility_action(ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: node_id,
        data: None,
    });
    assert!(accepted, "accessibility click rejected for: {label}");
    render_once(ctx, target, app)
}

fn click_button(
    ctx: &mut Context,
    target: &mut Offscreen,
    app: &mut Harness,
    label: &str,
) -> FrameOutput {
    let node_id = find_button(ctx, label);
    click_node(ctx, target, app, node_id, label)
}

fn click_tab_prefix(
    ctx: &mut Context,
    target: &mut Offscreen,
    app: &mut Harness,
    prefix: &str,
) -> FrameOutput {
    let node_id = find_node_prefix(ctx, Role::Tab, prefix);
    click_node(ctx, target, app, node_id, prefix)
}

fn click_radio(
    ctx: &mut Context,
    target: &mut Offscreen,
    app: &mut Harness,
    label: &str,
) -> FrameOutput {
    let node_id = find_node(ctx, Role::RadioButton, label);
    click_node(ctx, target, app, node_id, label)
}

fn set_text_input(
    ctx: &mut Context,
    target: &mut Offscreen,
    app: &mut Harness,
    value: &str,
) -> FrameOutput {
    let tree = ctx.accessibility();
    let node_id = tree
        .nodes
        .iter()
        .find(|(_, node)| node.role() == Role::TextInput)
        .map(|(id, _)| *id)
        .expect("text input not found in access tree");
    let accepted = ctx.accessibility_action(ActionRequest {
        action: Action::SetValue,
        target_tree: TreeId::ROOT,
        target_node: node_id,
        data: Some(ActionData::Value(value.to_owned().into())),
    });
    assert!(accepted, "accessibility SetValue rejected");
    render_once(ctx, target, app)
}

fn sample_snapshot(route: &str) -> Value {
    json!({
        "_route": route,
        "_busy": false,
        "_error": "",
        "notifications": [
            {
                "id": "n1",
                "module": "paste-image",
                "title": "截图粘贴失败",
                "body": "剪贴板格式不受支持，请重试。",
                "level": "error",
                "time": "2026-12-26 11:00:00",
                "read": false
            },
            {
                "id": "n2",
                "module": "ime-manager",
                "title": "输入法配置已同步",
                "body": "当前使用默认中英文切换方案。",
                "level": "info",
                "time": "2026-12-26 10:55:00",
                "read": true
            }
        ],
        "logs": [
            {
                "id": "l1",
                "module": "runner",
                "time": "2026-12-26 11:01:00",
                "level": "info",
                "title": "启动完成",
                "message": "core runtime started cleanly",
                "state": "running"
            },
            {
                "id": "l2",
                "module": "audio-relay",
                "time": "2026-12-26 11:02:00",
                "level": "error",
                "title": "管道断开",
                "message": "broken pipe on stream endpoint",
                "state": "failed"
            }
        ],
        "activity": [
            {
                "id": "a1",
                "module": "file-transfer",
                "time": "2026-12-26 10:40:00",
                "level": "info",
                "title": "发送文件",
                "message": "report.pdf 已发送至手机端",
                "state": "completed"
            },
            {
                "id": "a2",
                "module": "audio-relay",
                "time": "2026-12-26 10:45:00",
                "level": "warning",
                "title": "重连音频服务",
                "message": "正在尝试第 2 次重连",
                "state": "degraded"
            }
        ],
        "diagnostics": {
            "version": "2.0.0",
            "os": "Windows 11",
            "uptime": 7325,
            "coreMiB": 64.5,
            "connected": true,
            "modules": [
                {
                    "id": "paste-image",
                    "title": "粘贴图片",
                    "state": "running",
                    "summary": "监听正常运行"
                },
                {
                    "id": "audio-relay",
                    "title": "音频中继",
                    "state": "error",
                    "summary": "连接超时，建议重启模块"
                }
            ]
        }
    })
}

#[test]
fn all_routes_render_in_light_and_dark_slate_themes() {
    let routes = ["notifications", "logs", "activity", "diagnostics", "unknown"];
    for dark in [false, true] {
        for route in routes {
            let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
            let mut ctx = Context::new(slate_theme(dark));
            let mut app = Harness::new(sample_snapshot(route));
            let output = render_once(&mut ctx, &mut target, &mut app);
            assert!(output.drawn, "route {route} (dark={dark}) should draw");
            let snap = target.snapshot();
            assert_eq!((snap.width, snap.height), (1120, 720));
            assert!(
                snap.pixels.iter().any(|&p| p != snap.pixels[0]),
                "route {route} (dark={dark}) rendered uniform pixels"
            );
        }
    }
}

#[test]
fn notifications_mark_and_clear_require_confirmation() {
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(sample_snapshot("notifications"));
    render_once(&mut ctx, &mut target, &mut app);

    click_button(&mut ctx, &mut target, &mut app, "标记为已读");
    assert_eq!(
        app.commands.pop(),
        Some((
            "notifications.mark".to_owned(),
            json!({ "id": "n1", "read": true })
        ))
    );

    click_button(&mut ctx, &mut target, &mut app, "清空通知");
    assert!(app.commands.is_empty());

    click_button(&mut ctx, &mut target, &mut app, "取消");
    assert!(app.commands.is_empty());

    click_button(&mut ctx, &mut target, &mut app, "清空通知");
    click_button(&mut ctx, &mut target, &mut app, "确认清空");
    assert_eq!(
        app.commands.pop(),
        Some(("notifications.clear".to_owned(), json!({})))
    );
}

#[test]
fn logs_search_copy_wrap_and_export_dialog_work() {
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(sample_snapshot("logs"));
    render_once(&mut ctx, &mut target, &mut app);

    // Search filters down to one matching log line.
    set_text_input(&mut ctx, &mut target, &mut app, "broken pipe");
    assert_eq!(count_buttons_with_prefix(&ctx, "查看日志详情："), 1);

    // Copy filtered logs captures only the matching entry.
    let copy_out = click_button(&mut ctx, &mut target, &mut app, "复制当前");
    let copied = copy_out.clipboard.unwrap_or_default();
    assert!(copied.contains("broken pipe on stream endpoint"));
    assert!(!copied.contains("core runtime started cleanly"));

    // Toggle wrap off and clear filter.
    click_button(&mut ctx, &mut target, &mut app, "换行：开");
    assert!(find_role_with_text(&ctx, Role::Button, "换行：关"));
    click_button(&mut ctx, &mut target, &mut app, "清除筛选");
    assert_eq!(count_buttons_with_prefix(&ctx, "查看日志详情："), 2);

    // Open export dialog; blank path validation prevents emission.
    click_button(&mut ctx, &mut target, &mut app, "导出日志");
    set_text_input(&mut ctx, &mut target, &mut app, "   ");
    click_button(&mut ctx, &mut target, &mut app, "确认导出");
    assert!(app.commands.is_empty());
    assert!(find_role_with_text(&ctx, Role::Label, "请输入导出文件路径"));

    // Valid path emits logs.export.
    set_text_input(&mut ctx, &mut target, &mut app, "export/runner.log");
    click_button(&mut ctx, &mut target, &mut app, "确认导出");
    assert_eq!(
        app.commands.pop(),
        Some((
            "logs.export".to_owned(),
            json!({ "path": "export/runner.log" })
        ))
    );
}

#[test]
fn activity_history_emits_navigation_and_restart() {
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(sample_snapshot("activity"));
    render_once(&mut ctx, &mut target, &mut app);

    click_button(&mut ctx, &mut target, &mut app, "打开模块");
    assert_eq!(
        app.commands.pop(),
        Some(("navigate".to_owned(), json!({ "id": "file-transfer" })))
    );

    click_button(&mut ctx, &mut target, &mut app, "重启模块");
    assert_eq!(
        app.commands.pop(),
        Some(("module.restart".to_owned(), json!({ "id": "file-transfer" })))
    );
}

#[test]
fn diagnostics_restart_navigate_copy_json_and_disconnected_banner() {
    let mut snapshot = sample_snapshot("diagnostics");
    snapshot["diagnostics"]["connected"] = json!(false);

    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(true));
    let mut app = Harness::new(snapshot);
    render_once(&mut ctx, &mut target, &mut app);

    assert!(find_role_with_text(
        &ctx,
        Role::Alert,
        "未能连接到后台核心进程"
    ));
    click_button(&mut ctx, &mut target, &mut app, "重试连接");
    assert_eq!(app.commands.pop(), Some(("refresh".to_owned(), json!({}))));

    click_button(&mut ctx, &mut target, &mut app, "重启模块");
    assert_eq!(
        app.commands.pop(),
        Some(("module.restart".to_owned(), json!({ "id": "paste-image" })))
    );

    click_button(&mut ctx, &mut target, &mut app, "打开模块");
    assert_eq!(
        app.commands.pop(),
        Some(("navigate".to_owned(), json!({ "id": "paste-image" })))
    );

    let copy_out = click_button(&mut ctx, &mut target, &mut app, "复制诊断 JSON");
    let copied = copy_out.clipboard.unwrap_or_default();
    assert!(copied.contains("\"version\": \"2.0.0\""));
}

#[test]
fn error_banner_busy_state_and_f5_refresh_shortcut() {
    let mut snapshot = sample_snapshot("activity");
    snapshot["_error"] = json!("请求核心超时");
    let mut target = Offscreen::new(1024.0, 680.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(snapshot);
    render_once(&mut ctx, &mut target, &mut app);

    assert!(find_role_with_text(&ctx, Role::Alert, "请求核心超时"));
    click_button(&mut ctx, &mut target, &mut app, "重试");
    assert_eq!(app.commands.pop(), Some(("refresh".to_owned(), json!({}))));

    ctx.input.push_shortcut(Shortcut::new(Key::F5));
    render_once(&mut ctx, &mut target, &mut app);
    assert_eq!(app.commands.pop(), Some(("refresh".to_owned(), json!({}))));

    app.snapshot["_busy"] = json!(true);
    ctx.input.push_shortcut(Shortcut::new(Key::F5));
    render_once(&mut ctx, &mut target, &mut app);
    assert!(app.commands.is_empty());
}

#[test]
fn long_log_and_notification_lists_are_virtualized() {
    let mut logs = Vec::with_capacity(5000);
    for i in 0..5000 {
        logs.push(json!({
            "id": format!("log-{i}"),
            "module": if i % 2 == 0 { "runner" } else { "broker" },
            "time": "2026-12-26 12:00:00",
            "level": if i % 10 == 0 { "error" } else { "info" },
            "title": format!("条目 {i}"),
            "message": format!("virtualized log payload #{i}"),
            "state": "running"
        }));
    }
    let snapshot = json!({
        "_route": "logs",
        "_busy": false,
        "_error": "",
        "logs": logs
    });

    let mut target = Offscreen::new(1120.0, 640.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(snapshot);
    let out = render_once(&mut ctx, &mut target, &mut app);
    assert!(out.drawn);

    let built_log_rows = count_buttons_with_prefix(&ctx, "查看日志详情：");
    assert!(
        built_log_rows > 0 && built_log_rows < 60,
        "expected virtualized subset of 5000 log rows, built {built_log_rows}"
    );

    let mut notifications = Vec::with_capacity(2000);
    for i in 0..2000 {
        notifications.push(json!({
            "id": format!("notif-{i}"),
            "module": "runner",
            "title": format!("通知 {i}"),
            "body": format!("notification payload #{i}"),
            "level": if i % 5 == 0 { "warning" } else { "info" },
            "time": "2026-12-26 12:00:00",
            "read": i % 2 == 0
        }));
    }
    app.snapshot = json!({
        "_route": "notifications",
        "_busy": false,
        "_error": "",
        "notifications": notifications
    });
    let out = render_once(&mut ctx, &mut target, &mut app);
    assert!(out.drawn);

    let built_notif_rows = count_buttons_with_prefix(&ctx, "查看通知详情：");
    assert!(
        built_notif_rows > 0 && built_notif_rows < 40,
        "expected virtualized subset of 2000 notification rows, built {built_notif_rows}"
    );
}

#[test]
fn bounded_eviction_notices_only_appear_when_dropped_positive() {
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(sample_snapshot("logs"));
    render_once(&mut ctx, &mut target, &mut app);
    assert!(!find_role_with_text(&ctx, Role::Alert, "已淘汰"));

    app.snapshot["logsDropped"] = json!(0);
    render_once(&mut ctx, &mut target, &mut app);
    assert!(!find_role_with_text(&ctx, Role::Alert, "已淘汰"));

    app.snapshot["logsDropped"] = json!(120);
    render_once(&mut ctx, &mut target, &mut app);
    assert!(find_role_with_text(&ctx, Role::Alert, "已淘汰 120 条较早日志"));
    assert!(find_role_with_text(&ctx, Role::Label, "已淘汰 120 条"));

    app.snapshot["_route"] = json!("notifications");
    app.snapshot["notificationsDropped"] = json!(0);
    render_once(&mut ctx, &mut target, &mut app);
    assert!(!find_role_with_text(&ctx, Role::Alert, "滚动通知历史"));

    app.snapshot["notificationsDropped"] = json!(45);
    render_once(&mut ctx, &mut target, &mut app);
    assert!(find_role_with_text(&ctx, Role::Alert, "已移除 45 条较早通知"));
    assert!(find_role_with_text(&ctx, Role::Alert, "未读通知不会被自动标为已读"));
}

#[test]
fn logs_filter_by_tool_module_chip() {
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(sample_snapshot("logs"));
    render_once(&mut ctx, &mut target, &mut app);

    assert_eq!(count_buttons_with_prefix(&ctx, "查看日志详情："), 2);
    click_button(&mut ctx, &mut target, &mut app, "audio-relay (1)");
    assert_eq!(count_buttons_with_prefix(&ctx, "查看日志详情："), 1);

    let copied = click_button(&mut ctx, &mut target, &mut app, "复制当前")
        .clipboard
        .unwrap_or_default();
    assert!(copied.contains("broken pipe on stream endpoint"));
    assert!(!copied.contains("core runtime started cleanly"));

    click_button(&mut ctx, &mut target, &mut app, "清除筛选");
    assert_eq!(count_buttons_with_prefix(&ctx, "查看日志详情："), 2);
}

#[test]
fn diagnostics_broker_audit_tab_filters_details_and_navigation() {
    let mut snapshot = sample_snapshot("diagnostics");
    snapshot["brokerAudit"] = json!([
        {
            "time": "2026-12-26 11:10:00",
            "module": "nssm-manager",
            "action": "service.start",
            "reason": "用户批准启动后台服务",
            "result": "allowed"
        },
        {
            "time": "2026-12-26 11:12:00",
            "module": "local-lag-cleaner",
            "action": "handle.close",
            "reason": "路径超出受保护范围，已阻止提权操作",
            "result": "denied"
        }
    ]);

    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(snapshot);
    render_once(&mut ctx, &mut target, &mut app);

    click_tab_prefix(&mut ctx, &mut target, &mut app, "提权审计 (2");
    assert_eq!(count_buttons_with_prefix(&ctx, "查看审计详情："), 2);

    click_radio(&mut ctx, &mut target, &mut app, "拒绝 (1)");
    assert_eq!(count_buttons_with_prefix(&ctx, "查看审计详情："), 1);
    assert!(find_role_with_text(
        &ctx,
        Role::Label,
        "路径超出受保护范围，已阻止提权操作"
    ));

    let copied = click_button(&mut ctx, &mut target, &mut app, "复制详情")
        .clipboard
        .unwrap_or_default();
    assert!(copied.contains("local-lag-cleaner"));
    assert!(copied.contains("已拒绝"));

    click_button(&mut ctx, &mut target, &mut app, "打开模块");
    assert_eq!(
        app.commands.pop(),
        Some(("navigate".to_owned(), json!({ "id": "local-lag-cleaner" })))
    );
}

#[test]
fn diagnostics_processes_tab_is_readonly_sorts_and_copies() {
    let mut snapshot = sample_snapshot("diagnostics");
    snapshot["processes"] = json!([
        { "name": "worker-lite", "pid": 202, "memoryMiB": 24.0, "cpu": 0.4 },
        { "name": "mpt-core", "pid": 101, "memoryMiB": 128.5, "cpu": 4.2 }
    ]);

    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(true));
    let mut app = Harness::new(snapshot);
    render_once(&mut ctx, &mut target, &mut app);

    click_tab_prefix(&mut ctx, &mut target, &mut app, "进程 (2)");
    assert!(find_role_with_text(&ctx, Role::Label, "只读视图"));
    assert!(!find_role_with_text(&ctx, Role::Button, "结束进程"));
    assert!(!find_role_with_text(&ctx, Role::Button, "终止"));

    click_radio(&mut ctx, &mut target, &mut app, "按内存");
    let copied = click_button(&mut ctx, &mut target, &mut app, "复制进程列表")
        .clipboard
        .unwrap_or_default();
    let core_pos = copied.find("mpt-core").expect("mpt-core missing");
    let worker_pos = copied.find("worker-lite").expect("worker-lite missing");
    assert!(core_pos < worker_pos, "expected higher memory process first");

    app.snapshot["processes"] = json!([]);
    render_once(&mut ctx, &mut target, &mut app);
    assert!(find_role_with_text(&ctx, Role::Label, "禁用进程监控时不会启动额外轮询"));
}

#[test]
fn diagnostics_long_audit_and_process_lists_are_virtualized() {
    let mut processes = Vec::with_capacity(2000);
    let mut audit = Vec::with_capacity(2000);
    for i in 0..2000 {
        processes.push(json!({
            "name": format!("proc-{i}"),
            "pid": 1000 + i,
            "memoryMiB": (i % 512) as f64 + 10.0,
            "cpu": (i % 20) as f64 * 0.5
        }));
        audit.push(json!({
            "time": "2026-12-26 12:00:00",
            "module": if i % 2 == 0 { "nssm-manager" } else { "local-lag-cleaner" },
            "action": format!("action.{i}"),
            "reason": format!("audit reason #{i}"),
            "result": if i % 10 == 0 { "denied" } else { "allowed" }
        }));
    }

    let snapshot = json!({
        "_route": "diagnostics",
        "_busy": false,
        "_error": "",
        "diagnostics": { "version": "2.0.0", "connected": true, "modules": [] },
        "processes": processes,
        "brokerAudit": audit
    });

    let mut target = Offscreen::new(1120.0, 640.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(snapshot);
    render_once(&mut ctx, &mut target, &mut app);

    click_tab_prefix(&mut ctx, &mut target, &mut app, "进程 (2000)");
    let built_proc_rows = count_buttons_with_prefix(&ctx, "查看进程详情：");
    assert!(
        built_proc_rows > 0 && built_proc_rows < 50,
        "expected virtualized subset of 2000 process rows, built {built_proc_rows}"
    );

    click_tab_prefix(&mut ctx, &mut target, &mut app, "提权审计 (2000");
    let built_audit_rows = count_buttons_with_prefix(&ctx, "查看审计详情：");
    assert!(
        built_audit_rows > 0 && built_audit_rows < 40,
        "expected virtualized subset of 2000 audit rows, built {built_audit_rows}"
    );
}

#[test]
fn error_with_empty_list_shows_recovery_state_and_resets_copied_flag() {
    let mut target = Offscreen::new(1024.0, 680.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(json!({
        "_route": "logs",
        "_busy": false,
        "_error": "IPC 管道断开",
        "logs": []
    }));
    render_once(&mut ctx, &mut target, &mut app);

    assert!(find_role_with_text(&ctx, Role::Label, "日志源不可用"));
    click_button(&mut ctx, &mut target, &mut app, "重新加载");
    assert_eq!(app.commands.pop(), Some(("refresh".to_owned(), json!({}))));

    let copied = click_button(&mut ctx, &mut target, &mut app, "复制错误")
        .clipboard
        .unwrap_or_default();
    assert_eq!(copied, "IPC 管道断开");
    assert!(find_role_with_text(&ctx, Role::Button, "已复制"));

    app.snapshot["_error"] = json!("认证令牌已过期");
    render_once(&mut ctx, &mut target, &mut app);
    assert!(find_role_with_text(&ctx, Role::Button, "复制错误"));

    app.snapshot["_error"] = json!("");
    app.snapshot["logs"] = sample_snapshot("logs")["logs"].clone();
    render_once(&mut ctx, &mut target, &mut app);
    assert!(!find_role_with_text(&ctx, Role::Alert, "认证令牌已过期"));
    assert_eq!(count_buttons_with_prefix(&ctx, "查看日志详情："), 2);
}

#[test]
fn notifications_filter_unread_and_toggle_back_to_unread() {
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(slate_theme(false));
    let mut app = Harness::new(sample_snapshot("notifications"));
    render_once(&mut ctx, &mut target, &mut app);

    click_radio(&mut ctx, &mut target, &mut app, "已读");
    assert_eq!(count_buttons_with_prefix(&ctx, "查看通知详情："), 1);

    click_button(&mut ctx, &mut target, &mut app, "标记为未读");
    assert_eq!(
        app.commands.pop(),
        Some((
            "notifications.mark".to_owned(),
            json!({ "id": "n2", "read": false })
        ))
    );
}
