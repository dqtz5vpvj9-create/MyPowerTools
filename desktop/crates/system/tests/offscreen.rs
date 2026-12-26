//! Offscreen integration tests verifying all management routes, theming, safety confirmations,
//! validation, keyboard dismissal, and exact emitted command payloads.

use cpui::accesskit::{Action, ActionData, ActionRequest, NodeId, Role, Toggled, TreeId};
use cpui::{App, Context, Key, Offscreen, Theme, Ui};
use mpt_system::Page;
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

    fn take_command(&mut self) -> Option<(String, Value)> {
        self.commands.drain(..).next()
    }
}

impl App for Harness {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some(cmd) = self.page.show(ui, &self.snapshot) {
            self.commands.push(cmd);
        }
    }
}

fn new_ctx(dark: bool) -> Context {
    let base = if dark { Theme::dark() } else { Theme::light() };
    Context::new(Theme {
        motion: 0.0,
        ..base
    })
}

fn render(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness) {
    ctx.frame(target, app);
}

fn find_node(ctx: &Context, role: Role, label_contains: &str) -> Option<NodeId> {
    let tree = ctx.accessibility();
    tree.nodes.iter().find_map(|(id, node)| {
        if node.role() != role {
            return None;
        }
        let label = node.label().unwrap_or("");
        let value = node.value().unwrap_or("");
        if label.contains(label_contains) || value.contains(label_contains) {
            Some(*id)
        } else {
            None
        }
    })
}

fn all_texts(ctx: &Context) -> Vec<String> {
    let tree = ctx.accessibility();
    let mut out = Vec::new();
    for (_, node) in &tree.nodes {
        if let Some(label) = node.label()
            && !label.is_empty()
        {
            out.push(label.to_owned());
        }
        if let Some(value) = node.value()
            && !value.is_empty()
        {
            out.push(value.to_owned());
        }
    }
    out
}

fn find_nodes(ctx: &Context, role: Role, label_contains: &str) -> Vec<NodeId> {
    let tree = ctx.accessibility();
    tree.nodes
        .iter()
        .filter_map(|(id, node)| {
            if node.role() != role {
                return None;
            }
            let label = node.label().unwrap_or("");
            let value = node.value().unwrap_or("");
            (label.contains(label_contains) || value.contains(label_contains)).then_some(*id)
        })
        .collect()
}

fn node_toggled(ctx: &Context, target: NodeId) -> Option<Toggled> {
    ctx.accessibility()
        .nodes
        .iter()
        .find(|(id, _)| *id == target)
        .and_then(|(_, node)| node.toggled())
}

fn node_numeric_value(ctx: &Context, target: NodeId) -> Option<f64> {
    ctx.accessibility()
        .nodes
        .iter()
        .find(|(id, _)| *id == target)
        .and_then(|(_, node)| node.numeric_value())
}

fn click_node(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, id: NodeId) -> bool {
    let accepted = ctx.accessibility_action(ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: id,
        data: None,
    });
    if accepted {
        render(ctx, target, app);
    }
    accepted
}

fn set_value(
    ctx: &mut Context,
    target: &mut Offscreen,
    app: &mut Harness,
    id: NodeId,
    text: &str,
) -> bool {
    let accepted = ctx.accessibility_action(ActionRequest {
        action: Action::SetValue,
        target_tree: TreeId::ROOT,
        target_node: id,
        data: Some(ActionData::Value(text.into())),
    });
    if accepted {
        render(ctx, target, app);
    }
    accepted
}

fn luminance(pixel: u32) -> f32 {
    let r = ((pixel >> 16) & 0xff) as f32 / 255.0;
    let g = ((pixel >> 8) & 0xff) as f32 / 255.0;
    let b = (pixel & 0xff) as f32 / 255.0;
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn rich_snapshot(route: &str) -> Value {
    json!({
        "_route": route,
        "_busy": false,
        "_error": "",
        "theme": "light",
        "tools": [
            {
                "id": "paste-image",
                "title": "粘贴图片",
                "description": "将剪贴板图片快速保存为文件。",
                "state": "ready",
                "enabled": true,
                "module": "paste-image"
            },
            {
                "id": "ime-manager",
                "title": "输入法管理",
                "description": "按应用自动切换输入法。",
                "state": "disabled",
                "enabled": false,
                "module": "ime-manager"
            }
        ],
        "services": [
            {
                "id": "svc-notify",
                "title": "通知同步服务",
                "state": "active",
                "executionMode": "managed",
                "generation": 4,
                "pid": 1824,
                "lastError": "",
                "uptime": 7500,
                "restartCount": 1,
                "toolId": "remote-notifications"
            },
            {
                "id": "svc-ddns",
                "title": "DDNS 服务",
                "state": "failed",
                "executionMode": "external",
                "generation": 2,
                "pid": 0,
                "lastError": "连接超时",
                "uptime": 0,
                "restartCount": 3,
                "toolId": "ddns"
            }
        ],
        "packages": [
            {
                "id": "pkg-notify",
                "title": "远程通知包",
                "version": "1.2.3",
                "state": "trusted"
            }
        ],
        "audit": [
            {
                "module": "nssm-manager",
                "action": "service.restart",
                "time": "2026-12-26 11:30:00",
                "result": "allowed",
                "reason": "用户已确认重启操作"
            },
            {
                "module": "local-lag-cleaner",
                "action": "cleanup.execute",
                "time": "2026-12-26 11:35:00",
                "result": "denied",
                "reason": "用户取消授权"
            }
        ],
        "moduleSettings": {
            "paste-image": {
                "schema": {
                    "type": "object",
                    "required": ["maxFiles"],
                    "properties": {
                        "autoSave": {
                            "type": "boolean",
                            "title": "自动保存",
                            "description": "粘贴时立即落盘"
                        },
                        "maxFiles": {
                            "type": "integer",
                            "title": "保留数量",
                            "minimum": 1,
                            "maximum": 100
                        },
                        "format": {
                            "type": "string",
                            "title": "图片格式",
                            "enum": ["png", "webp"]
                        },
                        "endpoint": {
                            "type": "string",
                            "title": "固定端点",
                            "readOnly": true
                        }
                    }
                },
                "values": {
                    "autoSave": false,
                    "maxFiles": 20,
                    "format": "png",
                    "endpoint": "local://paste"
                },
                "revision": 9
            },
            "raw-mod": {
                "schema": {},
                "values": {
                    "mode": "strict"
                },
                "revision": 3
            }
        }
    })
}

#[test]
fn renders_all_six_routes_cleanly_with_empty_snapshot_and_no_mock_items() {
    let mut target = Offscreen::new(960.0, 680.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);

    let expected_empty = [
        ("system", "系统总览"),
        ("settings", "暂无可配置模块"),
        ("modules", "暂无已注册组件"),
        ("services", "暂无已注册后台服务"),
        ("packages", "暂无已安装包"),
        ("permissions", "暂无权限操作记录"),
    ];

    for (route, needle) in expected_empty {
        let mut app = Harness::new(json!({ "_route": route }));
        render(&mut ctx, &mut target, &mut app);
        let texts = all_texts(&ctx);
        assert!(
            texts.iter().any(|t| t.contains(needle)),
            "route {route} missing expected empty state '{needle}'; got {texts:?}"
        );
        assert!(!target.snapshot().pixels.is_empty());
        assert!(app.commands.is_empty(), "passive render must emit no commands");
    }
}

#[test]
fn respects_light_and_dark_slate_themes() {
    let mut target = Offscreen::new(800.0, 600.0, 1.0).unwrap();

    let mut light_ctx = new_ctx(false);
    let mut light_app = Harness::new(json!({ "_route": "system", "theme": "light" }));
    render(&mut light_ctx, &mut target, &mut light_app);
    let light_bg = target.snapshot().pixels[0];
    assert!(luminance(light_bg) > 0.85, "expected light background, got {light_bg:#x}");

    let mut dark_ctx = new_ctx(false);
    let mut dark_app = Harness::new(json!({ "_route": "system", "theme": "dark" }));
    render(&mut dark_ctx, &mut target, &mut dark_app);
    let dark_bg = target.snapshot().pixels[0];
    assert!(luminance(dark_bg) < 0.15, "expected dark slate background, got {dark_bg:#x}");
}

#[test]
fn system_hub_navigates_to_target_routes_and_triggers_ota_check() {
    let mut target = Offscreen::new(960.0, 720.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(rich_snapshot("system"));
    render(&mut ctx, &mut target, &mut app);

    let open_services = find_node(&ctx, Role::Button, "打开后台服务").expect("open services button");
    assert!(click_node(&mut ctx, &mut target, &mut app, open_services));
    assert_eq!(
        app.take_command(),
        Some(("navigate".to_owned(), json!({ "id": "services" })))
    );

    let check_ota = find_node(&ctx, Role::Button, "检查更新").expect("ota check button");
    assert!(click_node(&mut ctx, &mut target, &mut app, check_ota));
    assert_eq!(app.take_command(), Some(("ota.check".to_owned(), json!({}))));
}

#[test]
fn settings_switches_theme_loads_module_validates_and_saves_typed_patch() {
    let mut target = Offscreen::new(980.0, 780.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(rich_snapshot("settings"));
    render(&mut ctx, &mut target, &mut app);

    // Switch theme to dark.
    let dark_radio = find_node(&ctx, Role::RadioButton, "深色").expect("dark theme option");
    assert!(click_node(&mut ctx, &mut target, &mut app, dark_radio));
    assert_eq!(
        app.take_command(),
        Some(("theme".to_owned(), json!({ "theme": "dark" })))
    );

    // Edit integer out of range -> Save must remain disabled.
    let max_files = find_node(&ctx, Role::TextInput, "保留数量").expect("maxFiles input");
    assert!(set_value(&mut ctx, &mut target, &mut app, max_files, "999"));
    let save_btn = find_node(&ctx, Role::Button, "保存设置").expect("save button");
    assert!(
        !click_node(&mut ctx, &mut target, &mut app, save_btn),
        "save button must stay disabled when validation fails"
    );
    assert!(all_texts(&ctx).iter().any(|t| t.contains("不能大于 100")));

    // Fix value and save -> emits exact typed patch + revision.
    let max_files = find_node(&ctx, Role::TextInput, "保留数量").expect("maxFiles input");
    assert!(set_value(&mut ctx, &mut target, &mut app, max_files, "42"));
    let auto_save = find_node(&ctx, Role::Switch, "自动保存").expect("autoSave switch");
    assert!(click_node(&mut ctx, &mut target, &mut app, auto_save));
    let save_btn = find_node(&ctx, Role::Button, "保存设置").expect("save button");
    assert!(click_node(&mut ctx, &mut target, &mut app, save_btn));
    assert_eq!(
        app.take_command(),
        Some((
            "settings.save".to_owned(),
            json!({
                "id": "paste-image",
                "revision": 9,
                "patch": {
                    "autoSave": true,
                    "maxFiles": 42
                }
            })
        ))
    );

    // Select raw-mod -> emits settings.load and falls back to raw JSON editor.
    let raw_btn = find_node(&ctx, Role::Button, "raw-mod").expect("raw-mod picker");
    assert!(click_node(&mut ctx, &mut target, &mut app, raw_btn));
    assert_eq!(
        app.take_command(),
        Some(("settings.load".to_owned(), json!({ "id": "raw-mod" })))
    );
    assert!(find_node(&ctx, Role::MultilineTextInput, "高级设置").is_some());
}

#[test]
fn modules_enable_is_immediate_while_disable_requires_safety_confirmation() {
    let mut target = Offscreen::new(960.0, 680.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(rich_snapshot("modules"));
    render(&mut ctx, &mut target, &mut app);

    // Enable disabled module -> immediate command.
    let enable_sw =
        find_node(&ctx, Role::Switch, "切换组件 输入法管理").expect("ime-manager switch");
    assert!(click_node(&mut ctx, &mut target, &mut app, enable_sw));
    assert_eq!(
        app.take_command(),
        Some((
            "module.enable".to_owned(),
            json!({ "id": "ime-manager", "enabled": true })
        ))
    );

    // Disable enabled module -> opens dialog, Escape cancels without command.
    let disable_sw =
        find_node(&ctx, Role::Switch, "切换组件 粘贴图片").expect("paste-image switch");
    assert!(click_node(&mut ctx, &mut target, &mut app, disable_sw));
    assert!(app.commands.is_empty());
    assert!(find_node(&ctx, Role::Dialog, "停用组件").is_some());
    ctx.input.push_key(Key::Escape);
    render(&mut ctx, &mut target, &mut app);
    assert!(app.commands.is_empty());
    assert!(find_node(&ctx, Role::Dialog, "停用组件").is_none());

    // Disable again -> explicit confirm emits module.enable false.
    let disable_sw =
        find_node(&ctx, Role::Switch, "切换组件 粘贴图片").expect("paste-image switch");
    assert!(click_node(&mut ctx, &mut target, &mut app, disable_sw));
    let confirm = find_node(&ctx, Role::Button, "停用组件").expect("confirm disable button");
    assert!(click_node(&mut ctx, &mut target, &mut app, confirm));
    assert_eq!(
        app.take_command(),
        Some((
            "module.enable".to_owned(),
            json!({ "id": "paste-image", "enabled": false })
        ))
    );
}

#[test]
fn services_start_immediate_and_stop_restart_confirm_with_exact_payloads() {
    let mut target = Offscreen::new(980.0, 740.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(rich_snapshot("services"));
    render(&mut ctx, &mut target, &mut app);

    // Failed service starts directly.
    let start_btn = find_node(&ctx, Role::Button, "启动 DDNS 服务").expect("start ddns button");
    assert!(click_node(&mut ctx, &mut target, &mut app, start_btn));
    assert_eq!(
        app.take_command(),
        Some(("service.start".to_owned(), json!({ "id": "svc-ddns" })))
    );

    // Stop requires confirmation.
    let stop_btn = find_node(&ctx, Role::Button, "停止 通知同步服务").expect("stop notify button");
    assert!(click_node(&mut ctx, &mut target, &mut app, stop_btn));
    assert!(app.commands.is_empty());
    let confirm_stop = find_node(&ctx, Role::Button, "停止服务").expect("confirm stop button");
    assert!(click_node(&mut ctx, &mut target, &mut app, confirm_stop));
    assert_eq!(
        app.take_command(),
        Some(("service.stop".to_owned(), json!({ "id": "svc-notify" })))
    );

    // Restart requires confirmation.
    let restart_btn =
        find_node(&ctx, Role::Button, "重启 通知同步服务").expect("restart notify button");
    assert!(click_node(&mut ctx, &mut target, &mut app, restart_btn));
    assert!(app.commands.is_empty());
    let confirm_restart = find_node(&ctx, Role::Button, "立即重启").expect("confirm restart");
    assert!(click_node(&mut ctx, &mut target, &mut app, confirm_restart));
    assert_eq!(
        app.take_command(),
        Some(("service.restart".to_owned(), json!({ "id": "svc-notify" })))
    );
}

#[test]
fn packages_and_ota_require_safety_confirmation_and_emit_expected_commands() {
    let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(rich_snapshot("packages"));
    render(&mut ctx, &mut target, &mut app);

    for (trigger, confirm_label, expected_cmd, expected_args) in [
        (
            "修复 远程通知包",
            "开始修复",
            "package.repair",
            json!({ "id": "pkg-notify" }),
        ),
        (
            "恢复 远程通知包 到上一版本",
            "恢复上一版本",
            "package.rollback",
            json!({ "id": "pkg-notify" }),
        ),
        (
            "卸载 远程通知包",
            "确认卸载",
            "package.remove",
            json!({ "id": "pkg-notify" }),
        ),
    ] {
        let btn = find_node(&ctx, Role::Button, trigger).expect(trigger);
        assert!(click_node(&mut ctx, &mut target, &mut app, btn));
        assert!(app.commands.is_empty(), "{trigger} must prompt before emitting");
        let confirm = find_node(&ctx, Role::Button, confirm_label).expect(confirm_label);
        assert!(click_node(&mut ctx, &mut target, &mut app, confirm));
        assert_eq!(
            app.take_command(),
            Some((expected_cmd.to_owned(), expected_args))
        );
    }

    // Without real OTA check data, Apply stays disabled and never emits fallback `{}`.
    let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("disabled apply btn");
    assert!(!click_node(&mut ctx, &mut target, &mut app, apply_btn));
    assert!(app.commands.is_empty());
}

#[test]
fn busy_and_error_banners_lock_actions_and_permissions_filter_audit_entries() {
    let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut busy_snap = rich_snapshot("packages");
    busy_snap["_busy"] = json!(true);
    busy_snap["_error"] = json!("网络请求超时");
    let mut app = Harness::new(busy_snap);
    render(&mut ctx, &mut target, &mut app);
    let texts = all_texts(&ctx);
    assert!(texts.iter().any(|t| t.contains("执行中")));
    assert!(texts.iter().any(|t| t.contains("网络请求超时")));
    let check_btn = find_node(&ctx, Role::Button, "检查更新").expect("ota check");
    assert!(!click_node(&mut ctx, &mut target, &mut app, check_btn));

    let mut audit_ctx = new_ctx(true);
    let mut audit_app = Harness::new(rich_snapshot("permissions"));
    render(&mut audit_ctx, &mut target, &mut audit_app);
    assert!(all_texts(&audit_ctx).iter().any(|t| t.contains("service.restart")));
    assert!(all_texts(&audit_ctx).iter().any(|t| t.contains("cleanup.execute")));

    let denied_filter = find_node(&audit_ctx, Role::RadioButton, "拒绝/失败").expect("denied filter");
    assert!(click_node(&mut audit_ctx, &mut target, &mut audit_app, denied_filter));
    let filtered = all_texts(&audit_ctx);
    assert!(filtered.iter().any(|t| t.contains("cleanup.execute")));
    assert!(!filtered.iter().any(|t| t.contains("service.restart")));
}

#[test]
fn services_optional_autostart_and_log_tail_links() {
    let snap = json!({
        "_route": "services",
        "services": [
            {
                "id": "svc-on",
                "title": "通知服务",
                "state": "active",
                "executionMode": "managed",
                "generation": 2,
                "pid": 1111,
                "lastError": "",
                "uptime": 3600,
                "restartCount": 0,
                "toolId": "remote-notifications",
                "autostart": true,
                "version": "1.2.0",
                "ready": true
            },
            {
                "id": "svc-off",
                "title": "内置同步",
                "state": "inactive",
                "executionMode": "embedded",
                "generation": 1,
                "pid": 0,
                "lastError": "",
                "uptime": 0,
                "restartCount": 0,
                "toolId": "sync",
                "autostart": false
            },
            {
                "id": "svc-no-auto",
                "title": "外部 DDNS",
                "state": "failed",
                "executionMode": "external",
                "generation": 3,
                "pid": 0,
                "lastError": "连接超时",
                "uptime": 0,
                "restartCount": 4,
                "toolId": "ddns"
            }
        ]
    });

    let mut target = Offscreen::new(1020.0, 780.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(snap);
    render(&mut ctx, &mut target, &mut app);

    // Only services with an explicit boolean autostart field render an autostart switch.
    let auto_switches = find_nodes(&ctx, Role::Switch, "开机自启");
    assert_eq!(auto_switches.len(), 2, "must not fabricate autostart switches");

    let on_id = find_node(&ctx, Role::Switch, "切换服务 通知服务 开机自启").expect("on switch");
    let off_id = find_node(&ctx, Role::Switch, "切换服务 内置同步 开机自启").expect("off switch");
    assert_eq!(node_toggled(&ctx, on_id), Some(Toggled::True));
    assert_eq!(node_toggled(&ctx, off_id), Some(Toggled::False));

    assert!(click_node(&mut ctx, &mut target, &mut app, on_id));
    assert_eq!(
        app.take_command(),
        Some((
            "desktop.autostart".to_owned(),
            json!({ "id": "svc-on", "enabled": false })
        ))
    );

    let off_id = find_node(&ctx, Role::Switch, "切换服务 内置同步 开机自启").expect("off switch");
    assert!(click_node(&mut ctx, &mut target, &mut app, off_id));
    assert_eq!(
        app.take_command(),
        Some((
            "desktop.autostart".to_owned(),
            json!({ "id": "svc-off", "enabled": true })
        ))
    );

    let texts = all_texts(&ctx);
    assert!(texts.iter().any(|t| t.contains("独立运行")));
    assert!(texts.iter().any(|t| t.contains("内置运行")));
    assert!(texts.iter().any(|t| t.contains("外部服务")));
    assert!(texts.iter().any(|t| t.contains("连接超时")));

    let log_btn = find_node(&ctx, Role::Button, "查看 外部 DDNS 日志").expect("service log button");
    assert!(click_node(&mut ctx, &mut target, &mut app, log_btn));
    assert_eq!(
        app.take_command(),
        Some(("navigate".to_owned(), json!({ "id": "logs" })))
    );
}

#[test]
fn modules_settings_and_hub_expose_hotkey_and_log_navigation() {
    let mut snap = rich_snapshot("modules");
    snap["hotkeys"] = json!([
        {
            "id": "hk-paste",
            "moduleId": "paste-image",
            "commandId": "paste.capture",
            "gesture": "Ctrl+Shift+V",
            "defaultGesture": "Ctrl+Alt+V",
            "state": "conflict",
            "message": "与系统快捷键冲突"
        }
    ]);
    snap["ota"] = json!({
        "currentVersion": "1.0.0",
        "latestVersion": "1.4.0",
        "available": true
    });

    let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(snap.clone());
    render(&mut ctx, &mut target, &mut app);

    assert!(all_texts(&ctx).iter().any(|t| t.contains("快捷键冲突")));
    let detail_toggle = find_node(&ctx, Role::Button, "详情与操作").expect("module collapsible");
    assert!(click_node(&mut ctx, &mut target, &mut app, detail_toggle));
    let shortcut_btn = find_node(&ctx, Role::Button, "粘贴图片 快捷键").expect("module hotkey btn");
    assert!(click_node(&mut ctx, &mut target, &mut app, shortcut_btn));
    assert_eq!(
        app.take_command(),
        Some(("navigate".to_owned(), json!({ "id": "shortcuts" })))
    );
    let log_btn = find_node(&ctx, Role::Button, "查看 粘贴图片 日志").expect("module log btn");
    assert!(click_node(&mut ctx, &mut target, &mut app, log_btn));
    assert_eq!(
        app.take_command(),
        Some(("navigate".to_owned(), json!({ "id": "logs" })))
    );

    // Settings displays real hotkey conflict diagnostics and links to shortcuts center.
    app.snapshot = snap.clone();
    app.snapshot["_route"] = json!("settings");
    render(&mut ctx, &mut target, &mut app);
    let settings_texts = all_texts(&ctx);
    assert!(settings_texts.iter().any(|t| t.contains("Ctrl+Shift+V")));
    assert!(settings_texts.iter().any(|t| t.contains("与系统快捷键冲突")));
    let open_sc = find_node(&ctx, Role::Button, "打开快捷键中心").expect("open shortcuts center");
    assert!(click_node(&mut ctx, &mut target, &mut app, open_sc));
    assert_eq!(
        app.take_command(),
        Some(("navigate".to_owned(), json!({ "id": "shortcuts" })))
    );

    // System hub surfaces OTA availability and maintenance links.
    app.snapshot = snap;
    app.snapshot["_route"] = json!("system");
    render(&mut ctx, &mut target, &mut app);
    assert!(all_texts(&ctx).iter().any(|t| t.contains("发现新版本 v1.4.0")));
    let hub_logs = find_node(&ctx, Role::Button, "查看日志").expect("hub logs btn");
    assert!(click_node(&mut ctx, &mut target, &mut app, hub_logs));
    assert_eq!(
        app.take_command(),
        Some(("navigate".to_owned(), json!({ "id": "logs" })))
    );
    let hub_sc = find_node(&ctx, Role::Button, "键盘快捷键").expect("hub shortcuts btn");
    assert!(click_node(&mut ctx, &mut target, &mut app, hub_sc));
    assert_eq!(
        app.take_command(),
        Some(("navigate".to_owned(), json!({ "id": "shortcuts" })))
    );
}

#[test]
fn packages_ota_progress_closure_consent_installer_and_errors() {
    let mut snap = rich_snapshot("packages");
    snap["ota"] = json!({
        "channel": "stable",
        "mode": "dev-overlay",
        "signed": true,
        "currentVersion": "1.2.0",
        "latestVersion": "1.4.0",
        "overlayVersion": "dev-2026",
        "available": true,
        "status": "downloading",
        "progress": {
            "file": "MyPowerTools-win-x64.zip",
            "receivedBytes": 5_242_880,
            "totalBytes": 10_485_760,
            "stage": "downloading"
        },
        "closure": {
            "targets": [
                { "id": "shell", "displayName": "MyPowerTools" },
                { "id": "runner", "displayName": "MyPowerTools Runner" }
            ],
            "footnote": "完成后会自动重新打开已关闭的程序。"
        },
        "installer": {
            "kind": "velopack",
            "platform": "win-x64",
            "distribution": "full",
            "fileName": "MyPowerTools-1.4.0-full.nupkg",
            "sizeBytes": 52_428_800
        }
    });

    let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(snap.clone());
    render(&mut ctx, &mut target, &mut app);

    let progress_id = find_node(&ctx, Role::ProgressIndicator, "").expect("ota progress bar");
    let numeric = node_numeric_value(&ctx, progress_id).expect("numeric value");
    assert!((numeric - 0.5).abs() < 0.01, "expected 0.5 progress, got {numeric}");

    let texts = all_texts(&ctx);
    assert!(texts.iter().any(|t| t.contains("5.0 MB / 10.0 MB (50%)")));
    assert!(texts.iter().any(|t| t.contains("当前版本 v1.2.0")));
    assert!(texts.iter().any(|t| t.contains("最新版本 v1.4.0")));
    assert!(texts.iter().any(|t| t.contains("dev-2026")));
    assert!(texts.iter().any(|t| t.contains("MyPowerTools Runner")));

    let meta_toggle = find_node(&ctx, Role::Button, "更新详情").expect("ota details toggle");
    assert!(click_node(&mut ctx, &mut target, &mut app, meta_toggle));
    let meta_texts = all_texts(&ctx);
    assert!(meta_texts.iter().any(|t| t.contains("win-x64")));
    assert!(meta_texts.iter().any(|t| t.contains("velopack")));
    assert!(meta_texts.iter().any(|t| t.contains("50.0 MB")));

    // Stop downloading so apply becomes enabled and opens rich closure consent dialog.
    app.snapshot["ota"]["status"] = json!("available");
    render(&mut ctx, &mut target, &mut app);
    let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("apply ota");
    assert!(click_node(&mut ctx, &mut target, &mut app, apply_btn));
    assert!(app.commands.is_empty());
    assert!(find_node(&ctx, Role::Dialog, "确认开始更新").is_some());
    let dialog_texts = all_texts(&ctx);
    assert!(dialog_texts.iter().any(|t| t.contains("MyPowerTools Runner")));
    assert!(dialog_texts.iter().any(|t| t.contains("完成后会自动重新打开")));

    ctx.input.push_key(Key::Escape);
    render(&mut ctx, &mut target, &mut app);
    assert!(app.commands.is_empty());
    assert!(find_node(&ctx, Role::Dialog, "确认开始更新").is_none());

    let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("apply ota again");
    assert!(click_node(&mut ctx, &mut target, &mut app, apply_btn));
    let confirm = find_node(&ctx, Role::Button, "关闭并升级").expect("confirm ota apply");
    assert!(click_node(&mut ctx, &mut target, &mut app, confirm));
    assert_eq!(
        app.take_command(),
        Some((
            "ota.apply".to_owned(),
            json!({
                "confirmed": true,
                "channel": "stable",
                "consent": {
                    "currentVersion": "1.2.0",
                    "latestVersion": "1.4.0",
                    "overlayVersion": "dev-2026",
                    "installerName": "MyPowerTools-1.4.0-full.nupkg",
                    "closure": {
                        "footnote": "完成后会自动重新打开已关闭的程序。",
                        "targets": [
                            { "id": "shell", "displayName": "MyPowerTools" },
                            { "id": "runner", "displayName": "MyPowerTools Runner" }
                        ]
                    }
                }
            })
        ))
    );

    // Up-to-date snapshot disables apply button.
    app.snapshot["ota"] = json!({
        "currentVersion": "1.4.0",
        "latestVersion": "1.4.0",
        "available": false,
        "status": "up-to-date"
    });
    render(&mut ctx, &mut target, &mut app);
    let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("disabled apply btn");
    assert!(!click_node(&mut ctx, &mut target, &mut app, apply_btn));

    // Error snapshot renders error text and retry check button.
    app.snapshot["ota"] = json!({ "error": "更新源不可达" });
    render(&mut ctx, &mut target, &mut app);
    assert!(all_texts(&ctx).iter().any(|t| t.contains("更新源不可达")));
    let retry_check = find_node(&ctx, Role::Button, "重试检查").expect("retry check btn");
    assert!(click_node(&mut ctx, &mut target, &mut app, retry_check));
    assert_eq!(app.take_command(), Some(("ota.check".to_owned(), json!({}))));
}

#[test]
fn packages_trust_metadata_and_filter_without_fabrication() {
    let snap = json!({
        "_route": "packages",
        "packages": [
            {
                "id": "pkg-warn",
                "title": "本地实验包",
                "version": "0.9.0",
                "state": "installed",
                "publisher": "LocalDev",
                "trustState": "unsigned-local-trust",
                "trustPolicy": "strict",
                "hashes": "shared/package.hashes.json",
                "signaturePath": "shared/package.signature.json",
                "trustIssueCount": 1,
                "moduleIds": ["paste-image"],
                "issues": [
                    { "path": "shared/package.signature.json", "severity": "error", "message": "缺少有效签名" }
                ]
            },
            {
                "id": "pkg-min",
                "title": "精简包",
                "version": "1.0.0",
                "state": "trusted"
            }
        ]
    });

    let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(snap);
    render(&mut ctx, &mut target, &mut app);

    // Only the package carrying trust metadata shows the expandable metadata panel.
    let detail_buttons = find_nodes(&ctx, Role::Button, "安全校验与详情");
    assert_eq!(detail_buttons.len(), 1, "must not fabricate trust metadata sections");
    assert!(all_texts(&ctx).iter().any(|t| t.contains("缺少有效签名")));

    assert!(click_node(&mut ctx, &mut target, &mut app, detail_buttons[0]));
    let meta_texts = all_texts(&ctx);
    assert!(meta_texts.iter().any(|t| t.contains("shared/package.hashes.json")));
    assert!(meta_texts.iter().any(|t| t.contains("shared/package.signature.json")));

    let mod_link = find_node(&ctx, Role::Button, "配置 paste-image").expect("module config link");
    assert!(click_node(&mut ctx, &mut target, &mut app, mod_link));
    assert_eq!(
        app.take_command(),
        Some(("navigate".to_owned(), json!({ "id": "settings" })))
    );

    let attention_filter = find_node(&ctx, Role::RadioButton, "需注意").expect("attention filter");
    assert!(click_node(&mut ctx, &mut target, &mut app, attention_filter));
    let filtered = all_texts(&ctx);
    assert!(filtered.iter().any(|t| t.contains("本地实验包")));
    assert!(!filtered.iter().any(|t| t.contains("精简包")));
}

#[test]
fn confirmation_failure_shows_retry_banner_and_reconfirms_safely() {
    let mut target = Offscreen::new(1020.0, 780.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(rich_snapshot("services"));
    render(&mut ctx, &mut target, &mut app);

    let restart_btn = find_node(&ctx, Role::Button, "重启 通知同步服务").expect("restart btn");
    assert!(click_node(&mut ctx, &mut target, &mut app, restart_btn));
    let confirm = find_node(&ctx, Role::Button, "立即重启").expect("confirm restart");
    assert!(click_node(&mut ctx, &mut target, &mut app, confirm));
    assert_eq!(
        app.take_command(),
        Some(("service.restart".to_owned(), json!({ "id": "svc-notify" })))
    );

    // Host goes busy then reports failure.
    app.snapshot["_busy"] = json!(true);
    render(&mut ctx, &mut target, &mut app);
    app.snapshot["_busy"] = json!(false);
    app.snapshot["_error"] = json!("进程未在规定时间内退出");
    render(&mut ctx, &mut target, &mut app);

    let texts = all_texts(&ctx);
    assert!(texts.iter().any(|t| t.contains("上次操作失败：重启服务“通知同步服务”")));
    assert!(texts.iter().any(|t| t.contains("进程未在规定时间内退出")));

    // Retrying a confirmation-gated action re-opens confirmation with prior error context.
    let retry_btn = find_node(&ctx, Role::Button, "重新确认并重试").expect("reconfirm retry btn");
    assert!(click_node(&mut ctx, &mut target, &mut app, retry_btn));
    assert!(app.commands.is_empty());
    assert!(find_node(&ctx, Role::Dialog, "重启服务").is_some());
    assert!(all_texts(&ctx).iter().any(|t| t.contains("上次尝试失败：进程未在规定时间内退出")));

    ctx.input.push_key(Key::Escape);
    render(&mut ctx, &mut target, &mut app);
    assert!(app.commands.is_empty());

    // Confirm again -> emits exact command and clears banner after busy -> idle success.
    let retry_btn = find_node(&ctx, Role::Button, "重新确认并重试").expect("reconfirm retry btn 2");
    assert!(click_node(&mut ctx, &mut target, &mut app, retry_btn));
    let confirm = find_node(&ctx, Role::Button, "立即重启").expect("confirm retry restart");
    assert!(click_node(&mut ctx, &mut target, &mut app, confirm));
    assert_eq!(
        app.take_command(),
        Some(("service.restart".to_owned(), json!({ "id": "svc-notify" })))
    );

    app.snapshot["_busy"] = json!(true);
    app.snapshot["_error"] = json!("");
    render(&mut ctx, &mut target, &mut app);
    app.snapshot["_busy"] = json!(false);
    render(&mut ctx, &mut target, &mut app);
    assert!(!all_texts(&ctx).iter().any(|t| t.contains("上次操作失败")));
}

#[test]
fn settings_save_failure_preserves_draft_and_validates_string_length() {
    let mut snap = rich_snapshot("settings");
    snap["moduleSettings"]["paste-image"]["schema"]["properties"]["prefix"] = json!({
        "type": "string",
        "title": "文件前缀",
        "minLength": 2,
        "maxLength": 5
    });
    snap["moduleSettings"]["paste-image"]["values"]["prefix"] = json!("img");

    let mut target = Offscreen::new(1020.0, 860.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(snap);
    render(&mut ctx, &mut target, &mut app);

    let prefix_input = find_node(&ctx, Role::TextInput, "文件前缀").expect("prefix input");
    assert!(set_value(&mut ctx, &mut target, &mut app, prefix_input, "a"));
    assert!(all_texts(&ctx).iter().any(|t| t.contains("不能少于 2 个字符")));
    let save_btn = find_node(&ctx, Role::Button, "保存设置").expect("save disabled short");
    assert!(!click_node(&mut ctx, &mut target, &mut app, save_btn));

    let prefix_input = find_node(&ctx, Role::TextInput, "文件前缀").expect("prefix input 2");
    assert!(set_value(&mut ctx, &mut target, &mut app, prefix_input, "abcdef"));
    assert!(all_texts(&ctx).iter().any(|t| t.contains("不能超过 5 个字符")));

    let prefix_input = find_node(&ctx, Role::TextInput, "文件前缀").expect("prefix input 3");
    assert!(set_value(&mut ctx, &mut target, &mut app, prefix_input, "shot"));
    let save_btn = find_node(&ctx, Role::Button, "保存设置").expect("save valid");
    assert!(click_node(&mut ctx, &mut target, &mut app, save_btn));
    assert_eq!(
        app.take_command(),
        Some((
            "settings.save".to_owned(),
            json!({ "id": "paste-image", "revision": 9, "patch": { "prefix": "shot" } })
        ))
    );

    // Host fails save -> inline retry card appears and preserves draft.
    app.snapshot["_error"] = json!("修订号冲突");
    render(&mut ctx, &mut target, &mut app);
    assert!(all_texts(&ctx).iter().any(|t| t.contains("保存失败，你修改的内容已保留")));
    let retry_save = find_node(&ctx, Role::Button, "重试保存").expect("retry save btn");
    assert!(click_node(&mut ctx, &mut target, &mut app, retry_save));
    assert_eq!(
        app.take_command(),
        Some((
            "settings.save".to_owned(),
            json!({ "id": "paste-image", "revision": 9, "patch": { "prefix": "shot" } })
        ))
    );

    // Host advances revision -> conflict notice offers sync latest.
    app.snapshot["moduleSettings"]["paste-image"]["revision"] = json!(10);
    app.snapshot["moduleSettings"]["paste-image"]["values"]["prefix"] = json!("pic");
    app.snapshot["_error"] = json!("");
    render(&mut ctx, &mut target, &mut app);
    assert!(all_texts(&ctx).iter().any(|t| t.contains("已更新为 v10")));
    let sync_btn = find_node(&ctx, Role::Button, "同步最新").expect("sync latest btn");
    assert!(click_node(&mut ctx, &mut target, &mut app, sync_btn));
    assert!(all_texts(&ctx).iter().any(|t| t.contains("无未保存改动")));
}

#[test]
fn ota_apply_binds_displayed_consent_blocks_stale_and_reconfirms_on_retry() {
    let mut snap = rich_snapshot("packages");
    snap["ota"] = json!({
        "checkedAtUtc": "2026-12-26T04:55:00Z",
        "channel": "stable",
        "platform": "win-x64",
        "mode": "installed",
        "currentVersion": "1.0.0",
        "latestVersion": "1.2.0",
        "available": true,
        "signed": true,
        "package": { "kind": "full", "asset": "MyPowerTools-win-x64.zip", "size": 1024 }
    });
    let expected = json!({
        "confirmed": true,
        "channel": "stable",
        "consent": {
            "currentVersion": "1.0.0",
            "latestVersion": "1.2.0",
            "installerName": "MyPowerTools-win-x64.zip"
        }
    });

    let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    let mut app = Harness::new(snap.clone());
    render(&mut ctx, &mut target, &mut app);

    // If snapshot changes while dialog is open, Confirm must lock and emit nothing.
    let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("apply ota");
    assert!(click_node(&mut ctx, &mut target, &mut app, apply_btn));
    app.snapshot["ota"]["latestVersion"] = json!("1.3.0");
    render(&mut ctx, &mut target, &mut app);
    assert!(all_texts(&ctx).iter().any(|t| t.contains("更新信息已过期")));
    let confirm = find_node(&ctx, Role::Button, "关闭并升级").expect("stale confirm");
    assert!(!click_node(&mut ctx, &mut target, &mut app, confirm));
    assert!(app.commands.is_empty());
    ctx.input.push_key(Key::Escape);
    render(&mut ctx, &mut target, &mut app);

    // Confirm valid snapshot, simulate failure, verify retry re-confirms exact immutable payload.
    app.snapshot = snap;
    render(&mut ctx, &mut target, &mut app);
    let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("apply ota 2");
    assert!(click_node(&mut ctx, &mut target, &mut app, apply_btn));
    let confirm = find_node(&ctx, Role::Button, "关闭并升级").expect("confirm ota");
    assert!(click_node(&mut ctx, &mut target, &mut app, confirm));
    assert_eq!(app.take_command(), Some(("ota.apply".to_owned(), expected.clone())));

    app.snapshot["_busy"] = json!(true);
    render(&mut ctx, &mut target, &mut app);
    app.snapshot["_busy"] = json!(false);
    app.snapshot["_error"] = json!("更新器连接中断");
    render(&mut ctx, &mut target, &mut app);

    let retry = find_node(&ctx, Role::Button, "重新确认并重试").expect("retry ota");
    assert!(click_node(&mut ctx, &mut target, &mut app, retry));
    assert!(app.commands.is_empty());
    assert!(all_texts(&ctx).iter().any(|t| t.contains("更新器连接中断")));
    let confirm = find_node(&ctx, Role::Button, "关闭并升级").expect("confirm retry ota");
    assert!(click_node(&mut ctx, &mut target, &mut app, confirm));
    assert_eq!(app.take_command(), Some(("ota.apply".to_owned(), expected)));

    // Changing snapshot before retry also blocks re-confirming the stale payload.
    app.snapshot["_busy"] = json!(true);
    render(&mut ctx, &mut target, &mut app);
    app.snapshot["_busy"] = json!(false);
    app.snapshot["_error"] = json!("签名已过期");
    app.snapshot["ota"]["signed"] = json!(false);
    render(&mut ctx, &mut target, &mut app);
    let retry = find_node(&ctx, Role::Button, "重新确认并重试").expect("stale retry ota");
    assert!(click_node(&mut ctx, &mut target, &mut app, retry));
    let confirm = find_node(&ctx, Role::Button, "关闭并升级").expect("blocked retry confirm");
    assert!(!click_node(&mut ctx, &mut target, &mut app, confirm));
    assert!(app.commands.is_empty());
}

#[test]
fn narrow_viewport_renders_all_routes_cleanly_in_chinese() {
    let mut target = Offscreen::new(640.0, 720.0, 1.0).unwrap();
    let mut ctx = new_ctx(false);
    for (route, heading) in [
        ("system", "系统总览"),
        ("settings", "设置"),
        ("modules", "功能组件"),
        ("services", "后台服务"),
        ("packages", "更新与安装包"),
        ("permissions", "权限记录"),
    ] {
        let mut app = Harness::new(rich_snapshot(route));
        render(&mut ctx, &mut target, &mut app);
        assert!(all_texts(&ctx).iter().any(|t| t.contains(heading)));
        assert!(!target.snapshot().pixels.is_empty());
        assert!(app.commands.is_empty());
    }
}
