use cpui::accesskit::{Action, ActionData, ActionRequest, NodeId, Role, TreeId};
use cpui::{App, Context, FrameOutput, Key, Offscreen, Shortcut, Theme, Ui};
use mpt_palette::Page;
use mpt_palette::gesture::{
    display_gesture, export_overrides_json, parse_import_edits, replace_platform_bindings,
};
use mpt_palette::model::{ParamDrafts, build_shortcut_rows, parse_snapshot, preview_conflicts};
use serde_json::{Value, json};

struct Harness {
    page: Page,
    snapshot: Value,
    emitted: Option<(String, Value)>,
}

impl App for Harness {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some(action) = self.page.show(ui, &self.snapshot) {
            self.emitted = Some(action);
        }
    }
}

fn render_frame_with_output(
    ctx: &mut Context,
    target: &mut Offscreen,
    page: &mut Page,
    snapshot: &Value,
) -> (Option<(String, Value)>, FrameOutput) {
    let mut harness = Harness {
        page: std::mem::take(page),
        snapshot: snapshot.clone(),
        emitted: None,
    };
    let output = ctx.frame(target, &mut harness);
    *page = harness.page;
    (harness.emitted, output)
}

fn render_frame(
    ctx: &mut Context,
    target: &mut Offscreen,
    page: &mut Page,
    snapshot: &Value,
) -> Option<(String, Value)> {
    render_frame_with_output(ctx, target, page, snapshot).0
}

fn find_node(ctx: &Context, role: Role, label: &str) -> Option<(NodeId, cpui::accesskit::Node)> {
    let tree = ctx.accessibility();
    tree.nodes
        .into_iter()
        .find(|(_, node)| node.role() == role && node.label() == Some(label))
}

fn find_label_value(ctx: &Context, value: &str) -> Option<(NodeId, cpui::accesskit::Node)> {
    let tree = ctx.accessibility();
    tree.nodes
        .into_iter()
        .find(|(_, node)| node.role() == Role::Label && node.value() == Some(value))
}

struct ChromeHarness {
    page: Page,
    snapshot: Value,
    emitted: Option<(String, Value)>,
}

impl App for ChromeHarness {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let bg = ui.theme().background;
        ui.column().fill().bg(bg).children(|ui| {
            ui.row().w_fill().h_fill().children(|ui| {
                ui.column().w(216).h_fill().bg(bg).children(|_| {});
                ui.vertical_separator();
                ui.column().w_fill().h_fill().bg(bg).children(|ui| {
                    ui.row().w_fill().h(44).bg(bg).children(|_| {});
                    ui.separator();
                    ui.column()
                        .w_fill()
                        .h_fill()
                        .overflow_hidden()
                        .children(|ui| {
                            ui.column().fill().bg(bg).children(|ui| {
                                if let Some(action) = self.page.show(ui, &self.snapshot) {
                                    self.emitted = Some(action);
                                }
                            });
                        });
                });
            });
            ui.separator();
            ui.row().w_fill().h(26).bg(bg).children(|_| {});
        });
    }
}

fn render_chrome_frame(
    ctx: &mut Context,
    target: &mut Offscreen,
    page: &mut Page,
    snapshot: &Value,
) -> Option<(String, Value)> {
    let mut harness = ChromeHarness {
        page: std::mem::take(page),
        snapshot: snapshot.clone(),
        emitted: None,
    };
    ctx.frame(target, &mut harness);
    *page = harness.page;
    harness.emitted
}

fn region_bounds_in_frame(
    rect: cpui::accesskit::Rect,
    width: usize,
    height: usize,
) -> (usize, usize, usize, usize) {
    let x0 = rect.x0.floor().max(0.0) as usize;
    let y0 = rect.y0.floor().max(0.0) as usize;
    let x1 = (rect.x1.ceil().max(0.0) as usize).min(width);
    let y1 = (rect.y1.ceil().max(0.0) as usize).min(height);
    assert!(x1 > x0, "expected positive width in bounds: {rect:?}");
    assert!(y1 > y0, "expected positive height in bounds: {rect:?}");
    (x0, y0, x1, y1)
}

fn region_has_pixel_different_from(
    pixels: &[u32],
    width: usize,
    height: usize,
    rect: cpui::accesskit::Rect,
    reference: u32,
) -> bool {
    let (x0, y0, x1, y1) = region_bounds_in_frame(rect, width, height);
    (y0..y1).any(|y| {
        let row = &pixels[y * width..(y + 1) * width];
        row[x0..x1].iter().any(|&px| px != reference)
    })
}

fn region_distinct_pixel_count(
    pixels: &[u32],
    width: usize,
    height: usize,
    rect: cpui::accesskit::Rect,
) -> usize {
    let (x0, y0, x1, y1) = region_bounds_in_frame(rect, width, height);
    let mut seen = std::collections::HashSet::new();
    for y in y0..y1 {
        let row = &pixels[y * width..(y + 1) * width];
        for &px in &row[x0..x1] {
            seen.insert(px);
        }
    }
    seen.len()
}

fn assert_bounds_within(outer: cpui::accesskit::Rect, inner: cpui::accesskit::Rect, name: &str) {
    assert!(
        inner.x1 > inner.x0 && inner.y1 > inner.y0,
        "{name} must have positive size: {inner:?}"
    );
    assert!(
        inner.x0 >= outer.x0
            && inner.y0 >= outer.y0
            && inner.x1 <= outer.x1
            && inner.y1 <= outer.y1,
        "{name} bounds {inner:?} must lie inside {outer:?}"
    );
}

fn click_control(
    ctx: &mut Context,
    target: &mut Offscreen,
    page: &mut Page,
    snapshot: &Value,
    role: Role,
    label: &str,
) -> Option<(String, Value)> {
    let (id, _) = find_node(ctx, role, label)
        .unwrap_or_else(|| panic!("control not found: role={role:?}, label={label:?}"));
    assert!(ctx.accessibility_action(ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: id,
        data: None,
    }));
    render_frame(ctx, target, page, snapshot)
}

fn set_input_value(
    ctx: &mut Context,
    target: &mut Offscreen,
    page: &mut Page,
    snapshot: &Value,
    role: Role,
    label: &str,
    value: &str,
) -> Option<(String, Value)> {
    let (id, _) = find_node(ctx, role, label)
        .unwrap_or_else(|| panic!("input not found: role={role:?}, label={label:?}"));
    assert!(ctx.accessibility_action(ActionRequest {
        action: Action::SetValue,
        target_tree: TreeId::ROOT,
        target_node: id,
        data: Some(ActionData::Value(value.to_owned().into())),
    }));
    render_frame(ctx, target, page, snapshot)
}

fn palette_snapshot() -> Value {
    json!({
        "_route": "palette",
        "_busy": false,
        "_error": "",
        "platform": "windows",
        "revision": 3,
        "tools": [
            {
                "id": "paste-image",
                "title": "粘贴图片",
                "description": "将剪贴板图片快速保存为文件"
            },
            {
                "id": "ime-manager",
                "title": "输入法管理",
                "description": "配置中文与英文输入法布局"
            }
        ],
        "commands": [
            {
                "id": "shell.shortcuts.open",
                "title": "打开快捷键设置",
                "subtitle": "管理全局、应用与工具级快捷键",
                "module": "shortcuts",
                "kind": "navigation",
                "execution": "direct",
                "parameters": [],
                "danger": false,
                "requiresElevation": false
            },
            {
                "id": "cleanup.run",
                "title": "清理缓存目录",
                "subtitle": "按保留天数删除临时文件",
                "module": "local-lag-cleaner",
                "kind": "command",
                "execution": "dry_run",
                "parameters": [
                    { "id": "path", "label": "目标目录", "type": "text", "required": true, "defaultValue": "C:\\Temp" },
                    { "id": "days", "label": "保留天数", "type": "integer", "required": true, "defaultValue": "7" },
                    { "id": "ratio", "label": "采样比例", "type": "number", "required": false, "defaultValue": "" },
                    { "id": "recursive", "label": "递归子目录", "type": "boolean", "required": false, "defaultValue": true },
                    { "id": "token", "label": "审批令牌", "type": "password", "required": false, "defaultValue": "" }
                ],
                "danger": true,
                "requiresElevation": true
            }
        ],
        "shortcuts": [
            {
                "id": "shell.shortcuts.open",
                "title": "打开快捷键设置",
                "gesture": "Ctrl+Shift+K",
                "scope": "application",
                "toolId": "",
                "context": ""
            }
        ]
    })
}

fn shortcuts_snapshot() -> Value {
    json!({
        "_route": "shortcuts",
        "_busy": false,
        "_error": "",
        "platform": "windows",
        "revision": 7,
        "systemStatus": "系统快捷键已就绪",
        "shortcuts": [
            {
                "id": "shell.command-palette.open",
                "title": "打开命令面板",
                "owner": "MyPowerTools",
                "scope": "application",
                "toolId": "",
                "context": "",
                "gesture": "Ctrl+K",
                "bindings": [
                    { "gesture": "Ctrl+K", "platform": "windows" },
                    { "gesture": "Cmd+K", "platform": "macos" }
                ],
                "isUser": false,
                "disabled": false,
                "available": true
            },
            {
                "id": "shell.search.alt",
                "title": "备选搜索入口",
                "owner": "MyPowerTools",
                "scope": "application",
                "toolId": "",
                "context": "",
                "gesture": "Ctrl+K",
                "bindings": [
                    { "gesture": "Ctrl+K", "platform": "windows" },
                    { "gesture": "Cmd+K", "platform": "macos" }
                ],
                "isUser": true,
                "disabled": false,
                "available": true
            },
            {
                "id": "tool.a.save",
                "title": "工具 A 保存",
                "owner": "Tool A",
                "scope": "tool",
                "toolId": "tool-a",
                "context": "editor",
                "gesture": "Ctrl+K",
                "available": true
            },
            {
                "id": "tool.b.save",
                "title": "工具 B 保存",
                "owner": "Tool B",
                "scope": "tool",
                "toolId": "tool-b",
                "context": "editor",
                "gesture": "Ctrl+K",
                "available": true
            },
            {
                "id": "missing.tool.action",
                "title": "未安装工具操作",
                "owner": "已卸载工具",
                "scope": "tool",
                "toolId": "removed",
                "context": "",
                "gesture": "Ctrl+Alt+9",
                "isUser": true,
                "available": false
            },
            {
                "id": "runner.command-palette",
                "title": "全局唤起面板",
                "owner": "MyPowerTools",
                "scope": "system",
                "toolId": "",
                "context": "",
                "gesture": "Ctrl+Alt+Space",
                "available": true
            }
        ],
        "registrations": [
            {
                "shortcutId": "runner.command-palette",
                "requestedGesture": "Ctrl+Alt+Space",
                "actualGesture": "Ctrl+Alt+Space",
                "state": "unregister-failed",
                "message": "系统拒绝注销旧按键"
            }
        ]
    })
}

fn pixel_luminance(argb: u32) -> f32 {
    let r = ((argb >> 16) & 0xff) as f32 / 255.0;
    let g = ((argb >> 8) & 0xff) as f32 / 255.0;
    let b = (argb & 0xff) as f32 / 255.0;
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

#[test]
fn palette_renders_light_and_dark_themes_offscreen() {
    let snap = palette_snapshot();
    let mut light_target = Offscreen::new(960.0, 640.0, 1.0).unwrap();
    let mut light_ctx = Context::new(Theme::light());
    let mut light_page = Page::default();
    assert!(render_frame(&mut light_ctx, &mut light_target, &mut light_page, &snap).is_none());

    let mut dark_target = Offscreen::new(960.0, 640.0, 1.0).unwrap();
    let mut dark_ctx = Context::new(Theme::dark());
    let mut dark_page = Page::default();
    assert!(render_frame(&mut dark_ctx, &mut dark_target, &mut dark_page, &snap).is_none());

    let light_px = &light_target.snapshot().pixels;
    let dark_px = &dark_target.snapshot().pixels;
    assert_eq!(light_px.len(), 960 * 640);
    assert_eq!(dark_px.len(), 960 * 640);
    assert!(pixel_luminance(light_px[0]) > 0.8);
    assert!(pixel_luminance(dark_px[0]) < 0.25);
    assert_ne!(light_px, dark_px);
    assert!(light_px.iter().any(|&p| p != light_px[0]));
    assert!(dark_px.iter().any(|&p| p != dark_px[0]));
}

#[test]
fn palette_offscreen_1180x760_inside_fill_chrome_shows_search_and_rows() {
    let snap = palette_snapshot();
    let width = 1180usize;
    let height = 760usize;
    let main_rect = cpui::accesskit::Rect {
        x0: 217.0,
        y0: 45.0,
        x1: 1180.0,
        y1: 733.0,
    };
    let expected_titles = ["粘贴图片", "输入法管理", "打开快捷键设置", "清理缓存目录"];

    for (name, theme, expect_light) in [
        ("light", Theme::light(), true),
        ("dark", Theme::dark(), false),
    ] {
        let mut target = Offscreen::new(width as f32, height as f32, 1.0).unwrap();
        let mut ctx = Context::new(theme);
        let mut page = Page::default();
        assert!(render_chrome_frame(&mut ctx, &mut target, &mut page, &snap).is_none());

        let pixels = &target.snapshot().pixels;
        assert_eq!(pixels.len(), width * height, "{name} frame size");
        let bg = pixels[49 * width + 221];
        if expect_light {
            assert!(pixel_luminance(bg) > 0.8, "{name} background luminance");
        } else {
            assert!(pixel_luminance(bg) < 0.25, "{name} background luminance");
        }
        assert!(
            region_distinct_pixel_count(pixels, width, height, main_rect) > 5,
            "{name} main area must not be blank solid background"
        );

        let (_, search_node) = find_node(&ctx, Role::TextInput, "搜索工具和命令")
            .unwrap_or_else(|| panic!("{name} search box node missing"));
        let search_bounds = search_node.bounds().expect("search box bounds");
        assert_bounds_within(main_rect, search_bounds, "search box");
        assert!(
            search_bounds.x1 - search_bounds.x0 >= 100.0
                && search_bounds.y1 - search_bounds.y0 >= 20.0,
            "{name} search box must have visible dimensions: {search_bounds:?}"
        );
        assert!(
            region_has_pixel_different_from(pixels, width, height, search_bounds, bg),
            "{name} search box must paint over background"
        );
        assert!(
            region_distinct_pixel_count(pixels, width, height, search_bounds) >= 2,
            "{name} search box must render visible content"
        );

        let mut prev_y0 = search_bounds.y1;
        for title in expected_titles {
            let (_, row_node) = find_label_value(&ctx, title)
                .unwrap_or_else(|| panic!("{name} row title missing: {title}"));
            let row_bounds = row_node
                .bounds()
                .unwrap_or_else(|| panic!("{name} row title bounds missing: {title}"));
            assert_bounds_within(main_rect, row_bounds, title);
            assert!(
                row_bounds.y0 > prev_y0,
                "{name} row {title} ({row_bounds:?}) must sit below previous y={prev_y0}"
            );
            assert!(
                region_has_pixel_different_from(pixels, width, height, row_bounds, bg),
                "{name} row {title} must paint over background"
            );
            assert!(
                region_distinct_pixel_count(pixels, width, height, row_bounds) >= 2,
                "{name} row {title} must render visible glyphs"
            );
            prev_y0 = row_bounds.y0;
        }
    }
}

#[test]
fn palette_detail_renders_visible_panel_offscreen() {
    let snap = palette_snapshot();
    let width = 1180usize;
    let height = 760usize;
    let main_rect = cpui::accesskit::Rect {
        x0: 217.0,
        y0: 45.0,
        x1: 1180.0,
        y1: 733.0,
    };

    for (name, theme) in [("light", Theme::light()), ("dark", Theme::dark())] {
        let mut target = Offscreen::new(width as f32, height as f32, 1.0).unwrap();
        let mut ctx = Context::new(theme);
        let mut page = Page::default();
        assert!(page.open_command_detail(&snap, "cleanup.run"));
        assert!(render_chrome_frame(&mut ctx, &mut target, &mut page, &snap).is_none());

        let pixels = &target.snapshot().pixels;
        let bg = pixels[49 * width + 221];
        assert!(
            region_distinct_pixel_count(pixels, width, height, main_rect) > 5,
            "{name} detail main area must not be blank"
        );

        let (_, title_node) = find_label_value(&ctx, "清理缓存目录")
            .unwrap_or_else(|| panic!("{name} detail title missing"));
        let title_bounds = title_node.bounds().expect("detail title bounds");
        assert_bounds_within(main_rect, title_bounds, "detail title");
        assert!(
            region_has_pixel_different_from(pixels, width, height, title_bounds, bg)
                && region_distinct_pixel_count(pixels, width, height, title_bounds) >= 2,
            "{name} detail title must render visible glyphs"
        );

        let (_, exec_node) = find_node(&ctx, Role::Button, "确认执行")
            .unwrap_or_else(|| panic!("{name} detail execute button missing"));
        let exec_bounds = exec_node.bounds().expect("detail execute button bounds");
        assert_bounds_within(main_rect, exec_bounds, "detail execute button");
        assert!(
            region_has_pixel_different_from(pixels, width, height, exec_bounds, bg)
                && region_distinct_pixel_count(pixels, width, height, exec_bounds) >= 2,
            "{name} detail execute button must render visibly"
        );
    }
}

#[test]
fn shortcuts_and_empty_states_render_offscreen() {
    let snap = shortcuts_snapshot();
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::light());
    let mut page = Page::default();
    assert!(render_frame(&mut ctx, &mut target, &mut page, &snap).is_none());
    assert!(
        target
            .snapshot()
            .pixels
            .iter()
            .any(|&p| p != target.snapshot().pixels[0])
    );

    let empty = json!({
        "_route": "palette",
        "_busy": true,
        "_error": "宿主连接暂时不可用",
        "commands": [],
        "tools": [],
        "shortcuts": [],
        "revision": 0
    });
    let mut empty_page = Page::default();
    assert!(render_frame(&mut ctx, &mut target, &mut empty_page, &empty).is_none());
}

#[test]
fn palette_keyboard_navigation_respects_ime_preedit() {
    let snap = palette_snapshot();
    let mut target = Offscreen::new(960.0, 640.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::light());
    let mut page = Page::default();

    // Initial layout frame attaches IME to the autofocused search input.
    let (_, out) = render_frame_with_output(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected(), 0);
    assert!(out.ime);
    assert!(out.ime_area.is_some());

    // During active Chinese IME composition, Down/Enter/Escape must NOT navigate or close.
    ctx.input.preedit = "shuru".to_owned();
    ctx.input.push_key(Key::Down);
    assert!(render_frame(&mut ctx, &mut target, &mut page, &snap).is_none());
    assert_eq!(page.palette_selected(), 0);

    ctx.input.push_key(Key::Enter);
    assert!(render_frame(&mut ctx, &mut target, &mut page, &snap).is_none());
    assert!(!page.palette_in_detail());

    ctx.input.push_key(Key::Escape);
    assert!(render_frame(&mut ctx, &mut target, &mut page, &snap).is_none());

    // Once composition commits/clears, Down moves selection and Enter navigates to the tool.
    ctx.input.preedit.clear();
    ctx.input.push_key(Key::Down);
    assert!(render_frame(&mut ctx, &mut target, &mut page, &snap).is_none());
    assert_eq!(page.palette_selected(), 1);

    ctx.input.push_key(Key::Up);
    assert!(render_frame(&mut ctx, &mut target, &mut page, &snap).is_none());
    assert_eq!(page.palette_selected(), 0);

    ctx.input.push_key(Key::Enter);
    let action = render_frame(&mut ctx, &mut target, &mut page, &snap).expect("should navigate");
    assert_eq!(action.0, "navigate");
    assert_eq!(action.1["id"], "paste-image");
    assert_eq!(action.1["route"], "");

    // Escape in results view emits close.
    ctx.input.push_key(Key::Escape);
    let close = render_frame(&mut ctx, &mut target, &mut page, &snap).expect("should close");
    assert_eq!(close, ("close".to_owned(), json!({})));
}

#[test]
fn palette_selection_tracks_item_id_when_loaded_commands_change() {
    let mut snap = palette_snapshot();
    let mut target = Offscreen::new(960.0, 640.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::light());
    let mut page = Page::default();

    render_frame(&mut ctx, &mut target, &mut page, &snap);
    // Move to `paste-image` (alphabetically after `ime-manager`).
    assert_eq!(page.palette_selected_id(), Some("paste-image"));
    ctx.input.push_key(Key::Down);
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected_id(), Some("ime-manager"));

    // Insert a brand-new tool sorting ahead of `ime-manager`: selection must stay on `ime-manager`.
    snap["tools"].as_array_mut().unwrap().push(json!({
        "id": "aaa-new-tool",
        "title": "AAA 新工具",
        "description": "动态加载的工具"
    }));
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected_id(), Some("ime-manager"));

    // Remove the currently selected tool: selection clamps safely without panic.
    snap["tools"]
        .as_array_mut()
        .unwrap()
        .retain(|t| t["id"] != "ime-manager");
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert!(page.palette_selected_id().is_some());
    assert_ne!(page.palette_selected_id(), Some("ime-manager"));

    // Drop all tools and commands, then reload: selection resets cleanly to index 0.
    let empty = json!({
        "_route": "palette",
        "tools": [],
        "commands": [],
        "shortcuts": []
    });
    render_frame(&mut ctx, &mut target, &mut page, &empty);
    assert_eq!(page.palette_selected(), 0);
    assert_eq!(page.palette_selected_id(), None);

    render_frame(&mut ctx, &mut target, &mut page, &palette_snapshot());
    assert_eq!(page.palette_selected(), 0);
    assert_eq!(page.palette_selected_id(), Some("paste-image"));
}

#[test]
fn palette_recent_ordering_prioritizes_activated_and_host_recent_items() {
    let mut snap = palette_snapshot();
    snap["recent"] = json!(["shell.shortcuts.open"]);
    let mut target = Offscreen::new(960.0, 640.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::light());
    let mut page = Page::default();

    // Host recent item rises to the top on an empty query.
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected_id(), Some("shell.shortcuts.open"));

    // Navigate down to `ime-manager` and activate it.
    ctx.input.push_key(Key::Down);
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    ctx.input.push_key(Key::Down);
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected_id(), Some("ime-manager"));

    ctx.input.push_key(Key::Enter);
    let nav = render_frame(&mut ctx, &mut target, &mut page, &snap).expect("should navigate");
    assert_eq!(nav.0, "navigate");
    assert_eq!(nav.1["id"], "ime-manager");
    assert_eq!(page.palette_recent_ids().first().map(String::as_str), Some("ime-manager"));

    // Fresh query clear keeps `ime-manager` ahead of host recent `shell.shortcuts.open`.
    page.set_palette_query("输入");
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    page.set_palette_query("");
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected_id(), Some("ime-manager"));
}

#[test]
fn palette_blocks_disabled_tools_and_commands() {
    let mut snap = json!({
        "_route": "palette",
        "platform": "windows",
        "tools": [
            { "id": "paused-tool", "title": "维护工具", "description": "暂不可用", "state": "disabled", "disabledReason": "正在升级组件" }
        ],
        "commands": [
            {
                "id": "disabled.nav",
                "title": "禁用导航命令",
                "subtitle": "不应直接跳转",
                "kind": "navigation",
                "execution": "direct",
                "disabled": true,
                "disabledReason": "权限策略已禁用"
            }
        ],
        "shortcuts": []
    });
    let mut target = Offscreen::new(960.0, 640.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::light());
    let mut page = Page::default();

    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected_id(), Some("paused-tool"));

    // Disabled tool must NOT emit navigate.
    ctx.input.push_key(Key::Enter);
    assert!(render_frame(&mut ctx, &mut target, &mut page, &snap).is_none());

    // Disabled navigation command must open disabled detail instead of emitting navigate.
    ctx.input.push_key(Key::Down);
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected_id(), Some("disabled.nav"));
    ctx.input.push_key(Key::Enter);
    assert!(render_frame(&mut ctx, &mut target, &mut page, &snap).is_none());
    assert!(page.palette_in_detail());
    let (_, exec_btn) = find_node(&ctx, Role::Button, "已禁用").expect("disabled button shown");
    assert!(exec_btn.is_disabled());

    // If an open command is deleted from the snapshot, detail closes cleanly.
    snap["commands"] = json!([]);
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert!(!page.palette_in_detail());
}

#[test]
fn palette_detail_action_driven_validation_confirm_and_invalidation() {
    let snap = palette_snapshot();
    let mut target = Offscreen::new(960.0, 820.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::dark());
    let mut page = Page::default();

    assert!(page.open_command_detail(&snap, "cleanup.run"));
    render_frame(&mut ctx, &mut target, &mut page, &snap);

    // Execute is disabled until both dry-run and danger/elevation confirmations are checked.
    let (_, exec_btn) = find_node(&ctx, Role::Button, "确认执行").expect("exec button exists");
    assert!(exec_btn.is_disabled());

    // Invalid integer blocks parameter check and keeps Execute disabled.
    set_input_value(&mut ctx, &mut target, &mut page, &snap, Role::TextInput, "保留天数", "bad");
    click_control(&mut ctx, &mut target, &mut page, &snap, Role::Button, "校验参数");
    let (_, dry_chk) =
        find_node(&ctx, Role::CheckBox, "我已核对上方预演参数预览").expect("dry-run checkbox");
    assert!(dry_chk.is_disabled());

    // Restore valid integer, pass dry-run, confirm danger/elevation.
    set_input_value(&mut ctx, &mut target, &mut page, &snap, Role::TextInput, "保留天数", "14");
    click_control(&mut ctx, &mut target, &mut page, &snap, Role::Button, "校验参数");
    click_control(
        &mut ctx,
        &mut target,
        &mut page,
        &snap,
        Role::CheckBox,
        "我已知晓风险并确认执行此命令",
    );
    let (_, exec_btn) = find_node(&ctx, Role::Button, "确认执行").expect("exec button exists");
    assert!(!exec_btn.is_disabled());

    // Editing a parameter AFTER confirming must invalidate confirmations immediately.
    set_input_value(
        &mut ctx,
        &mut target,
        &mut page,
        &snap,
        Role::TextInput,
        "目标目录",
        "D:\\Cache",
    );
    let (_, exec_btn) = find_node(&ctx, Role::Button, "确认执行").expect("exec button exists");
    assert!(exec_btn.is_disabled());

    // Re-confirm with the new arguments (including password) and emit validated command.
    set_input_value(
        &mut ctx,
        &mut target,
        &mut page,
        &snap,
        Role::PasswordInput,
        "审批令牌",
        "sec-42",
    );
    click_control(&mut ctx, &mut target, &mut page, &snap, Role::Button, "校验参数");
    click_control(
        &mut ctx,
        &mut target,
        &mut page,
        &snap,
        Role::CheckBox,
        "我已知晓风险并确认执行此命令",
    );
    let emitted = click_control(&mut ctx, &mut target, &mut page, &snap, Role::Button, "确认执行")
        .expect("should emit command after validated confirmation");
    assert_eq!(emitted.0, "cleanup.run");
    assert_eq!(emitted.1["path"], "D:\\Cache");
    assert_eq!(emitted.1["days"], 14);
    assert_eq!(emitted.1["recursive"], true);
    assert_eq!(emitted.1["token"], "sec-42");
    assert!(emitted.1.get("ratio").is_none());
    assert_eq!(
        page.palette_recent_ids().first().map(String::as_str),
        Some("cleanup.run")
    );
}

#[test]
fn palette_filtering_and_search_shortcut_honor_ime_and_overrides() {
    let snap = json!({
        "_route": "palette",
        "platform": "windows",
        "tools": [
            { "id": "paste-image", "title": "粘贴图片", "description": "保存剪贴板图片" }
        ],
        "commands": [
            { "id": "shell.shortcuts.open", "title": "打开快捷键设置", "kind": "navigation", "execution": "direct", "parameters": [] }
        ],
        "shortcuts": [
            {
                "id": "shell.command-palette.open",
                "title": "搜索工具和命令",
                "scope": "application",
                "gesture": "Ctrl+Shift+O",
                "isUser": true,
                "allowInTextInput": true
            },
            {
                "id": "tool.notes.pin",
                "title": "置顶便签",
                "owner": "Notes",
                "scope": "tool",
                "toolId": "notes",
                "gesture": "Ctrl+Alt+P"
            }
        ]
    });
    let mut target = Offscreen::new(960.0, 640.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::light());
    let mut page = Page::default();

    render_frame(&mut ctx, &mut target, &mut page, &snap);

    // Filter to Shortcuts: unmatched shortcut `tool.notes.pin` is surfaced and navigates to shortcuts.
    click_control(&mut ctx, &mut target, &mut page, &snap, Role::RadioButton, "快捷键");
    assert_eq!(page.palette_selected_id(), Some("shell.shortcuts.open"));
    ctx.input.push_key(Key::Down);
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected_id(), Some("shell.command-palette.open"));
    ctx.input.push_key(Key::Down);
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(page.palette_selected_id(), Some("tool.notes.pin"));
    ctx.input.push_key(Key::Enter);
    let nav = render_frame(&mut ctx, &mut target, &mut page, &snap).expect("navigate shortcuts");
    assert_eq!(nav, ("navigate".to_owned(), json!({ "id": "shortcuts", "route": "shortcuts" })));

    // Type Chinese text directly into the focused search box via IME commit.
    click_control(&mut ctx, &mut target, &mut page, &snap, Role::RadioButton, "全部");
    let (search_id, _) = find_node(&ctx, Role::TextInput, "搜索工具和命令").unwrap();
    assert!(ctx.accessibility_action(ActionRequest {
        action: Action::Focus,
        target_tree: TreeId::ROOT,
        target_node: search_id,
        data: None,
    }));
    render_frame(&mut ctx, &mut target, &mut page, &snap);

    ctx.input.text.push_str("便签");
    let (_, out) = render_frame_with_output(&mut ctx, &mut target, &mut page, &snap);
    assert!(out.ime);
    assert_eq!(page.palette_query(), "便签");
    assert_eq!(page.palette_selected_id(), Some("tool.notes.pin"));

    // Move focus away to the filter control, then verify the overridden search shortcut
    // (`Ctrl+Shift+O`) is paused during IME preedit and restores focus once preedit clears.
    let (all_tab_id, _) = find_node(&ctx, Role::RadioButton, "全部").unwrap();
    assert!(ctx.accessibility_action(ActionRequest {
        action: Action::Focus,
        target_tree: TreeId::ROOT,
        target_node: all_tab_id,
        data: None,
    }));
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(ctx.accessibility().focus, all_tab_id);

    ctx.input.preedit = "bianqian".to_owned();
    ctx.input.push_shortcut(Shortcut::new('o').ctrl().shift());
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_ne!(ctx.accessibility().focus, search_id);

    ctx.input.preedit.clear();
    ctx.input.push_shortcut(Shortcut::new('o').ctrl().shift());
    let (_, out) = render_frame_with_output(&mut ctx, &mut target, &mut page, &snap);
    assert!(out.ime);
    assert_eq!(ctx.accessibility().focus, search_id);
}

#[test]
fn palette_detail_escape_returns_to_results_and_refocuses_search() {
    let snap = palette_snapshot();
    let mut target = Offscreen::new(960.0, 640.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::dark());
    let mut page = Page::default();

    assert!(page.open_command_detail(&snap, "cleanup.run"));
    render_frame(&mut ctx, &mut target, &mut page, &snap);

    // Preedit inside detail parameter protects composition from Escape.
    ctx.input.preedit = "lujing".to_owned();
    ctx.input.push_key(Key::Escape);
    assert!(render_frame(&mut ctx, &mut target, &mut page, &snap).is_none());
    assert!(page.palette_in_detail());

    // Clearing preedit lets Escape return to results and restore IME focus to search input.
    ctx.input.preedit.clear();
    ctx.input.push_key(Key::Escape);
    let (action, out) = render_frame_with_output(&mut ctx, &mut target, &mut page, &snap);
    assert!(action.is_none());
    assert!(!page.palette_in_detail());
    assert!(out.ime);
}

#[test]
fn parameter_validation_and_redacted_preview_behave_safely() {
    let snap = palette_snapshot();
    let data = parse_snapshot(&snap);
    let cmd = data
        .commands
        .iter()
        .find(|c| c.id == "cleanup.run")
        .unwrap();
    let mut drafts = ParamDrafts::from_params(&cmd.parameters);

    // Invalid integer rejected.
    drafts.text.insert("days".to_owned(), "abc".to_owned());
    assert!(drafts.build_args(&cmd.parameters).is_err());

    // Invalid non-finite float rejected.
    drafts.text.insert("days".to_owned(), "14".to_owned());
    drafts.text.insert("ratio".to_owned(), "NaN".to_owned());
    assert!(drafts.build_args(&cmd.parameters).is_err());

    // Valid values emit typed JSON; empty optional ratio omitted; password redacted in preview.
    drafts.text.insert("ratio".to_owned(), String::new());
    drafts.text.insert("token".to_owned(), "secret-123".to_owned());
    let preview = drafts.build_redacted_preview(&cmd.parameters);
    assert_eq!(preview["token"], "••••••");

    let args = drafts.build_args(&cmd.parameters).unwrap();
    assert_eq!(args["path"], "C:\\Temp");
    assert_eq!(args["days"], 14);
    assert_eq!(args["recursive"], true);
    assert_eq!(args["token"], "secret-123");
    assert!(args.get("ratio").is_none());
}

#[test]
fn shortcut_conflict_detection_and_platform_semantics() {
    let snap = shortcuts_snapshot();
    let data = parse_snapshot(&snap);
    let rows = build_shortcut_rows(&data);

    let find = |id: &str| rows.iter().find(|r| r.spec.id == id).unwrap();
    assert!(find("shell.command-palette.open").is_conflict);
    assert!(find("shell.search.alt").is_conflict);
    // User override `shell.search.alt` outranks default `shell.command-palette.open`.
    assert_eq!(
        find("shell.command-palette.open").overridden_by.as_deref(),
        Some("备选搜索入口")
    );
    assert!(find("shell.search.alt").overridden_by.is_none());
    assert_eq!(find("shell.search.alt").overrides, vec!["打开命令面板"]);
    // Different inactive tools may use the same key without conflict.
    assert!(!find("tool.a.save").is_conflict);
    assert!(!find("tool.b.save").is_conflict);
    // Unregister failure stays visibly flagged.
    assert!(find("runner.command-palette").unregister_failed);
    // Unavailable tool override is retained.
    assert!(!find("missing.tool.action").spec.available);

    // Preview conflict detects overlapping application gesture (Cmd == Win normalization).
    let target = &find("shell.command-palette.open").spec;
    let hits = preview_conflicts(&data.shortcuts, target, "macos", &["Win+K".to_owned()]);
    assert!(hits.contains(&"备选搜索入口".to_owned()));
    let distinct = preview_conflicts(&data.shortcuts, target, "macos", &["Ctrl+K".to_owned()]);
    assert!(!distinct.contains(&"备选搜索入口".to_owned()));
    assert_eq!(display_gesture("Win+K", "macos"), "Cmd+K");

    // Replacing windows preserves macos and linux bindings from "all".
    let tool_a = &find("tool.a.save").spec;
    let merged = replace_platform_bindings(&tool_a.bindings, "windows", &["Ctrl+S".to_owned()]);
    assert!(
        merged
            .iter()
            .any(|b| b.platform == "macos" && b.gesture == "Ctrl+K")
    );
    assert!(
        merged
            .iter()
            .any(|b| b.platform == "linux" && b.gesture == "Ctrl+K")
    );
    assert!(
        merged
            .iter()
            .any(|b| b.platform == "windows" && b.gesture == "Ctrl+S")
    );

    // Export -> import v1 round trip preserves bindings without extra fields.
    let exported = export_overrides_json(&[(tool_a.id.clone(), merged, false)]);
    let edits = parse_import_edits(&exported).unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["id"], "tool.a.save");
    assert_eq!(edits[0]["reset"], false);
}

#[test]
fn shortcut_recording_respects_ime_prevents_leak_and_route_switch() {
    let snap = shortcuts_snapshot();
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::light());
    let mut page = Page::default();

    page.select_shortcut("shell.command-palette.open");
    page.set_editor_platform("windows");
    page.set_recording(true);
    assert!(page.is_recording());

    // Active IME preedit prevents premature capture.
    ctx.input.preedit = "zhongwen".to_owned();
    ctx.input.push_shortcut(Shortcut::new('j').ctrl().shift());
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert!(page.is_recording());

    // Once preedit clears, the shortcut is captured, recording disarms, and stray text does NOT leak.
    ctx.input.preedit.clear();
    ctx.input.text.push('j');
    ctx.input.push_shortcut(Shortcut::new('j').ctrl().shift());
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert!(!page.is_recording());
    assert_eq!(page.shortcut_query(), "");
    assert_eq!(
        page.shortcut_draft("shell.command-palette.open", "windows"),
        Some("Ctrl+K\nCtrl+Shift+J")
    );

    // Recording the same combination again does not duplicate the line.
    page.set_recording(true);
    ctx.input.push_shortcut(Shortcut::new('j').ctrl().shift());
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(
        page.shortcut_draft("shell.command-palette.open", "windows"),
        Some("Ctrl+K\nCtrl+Shift+J")
    );

    // Switching routes disarms any active recording.
    page.set_recording(true);
    let mut pal_snap = snap.clone();
    pal_snap["_route"] = json!("palette");
    render_frame(&mut ctx, &mut target, &mut page, &pal_snap);
    assert!(!page.is_recording());
}

#[test]
fn shortcut_apply_preserves_other_platforms_drafts_on_error_and_undo() {
    let mut snap = shortcuts_snapshot();
    let mut target = Offscreen::new(1120.0, 920.0, 1.0).unwrap();
    let mut ctx = Context::new(Theme::light());
    let mut page = Page::default();

    page.select_shortcut("shell.command-palette.open");
    page.set_editor_platform("windows");
    render_frame(&mut ctx, &mut target, &mut page, &snap);

    // Edit Windows binding draft to invalid text first: Save button must stay disabled.
    set_input_value(
        &mut ctx,
        &mut target,
        &mut page,
        &snap,
        Role::MultilineTextInput,
        "快捷键绑定，每行一个组合键",
        "BadKeyName",
    );
    let (_, save_btn) = find_node(&ctx, Role::Button, "保存绑定").unwrap();
    assert!(save_btn.is_disabled());

    // Enter a valid replacement for Windows; macOS Cmd+K binding must be preserved in apply payload.
    set_input_value(
        &mut ctx,
        &mut target,
        &mut page,
        &snap,
        Role::MultilineTextInput,
        "快捷键绑定，每行一个组合键",
        "Ctrl+Shift+O",
    );
    let apply = click_control(&mut ctx, &mut target, &mut page, &snap, Role::Button, "保存绑定")
        .expect("should emit shortcuts.apply");
    assert_eq!(apply.0, "shortcuts.apply");
    assert_eq!(apply.1["revision"], 7);
    let bindings = apply.1["edits"][0]["bindings"].as_array().unwrap();
    assert!(bindings.iter().any(|b| b["platform"] == "macos" && b["gesture"] == "Win+K"));
    assert!(bindings.iter().any(|b| b["platform"] == "windows" && b["gesture"] == "Ctrl+Shift+O"));

    // Simulated revision conflict error keeps user's draft and does NOT advance Undo.
    snap["_error"] = json!("revision conflict: current revision is 8");
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert_eq!(
        page.shortcut_draft("shell.command-palette.open", "windows"),
        Some("Ctrl+Shift+O")
    );
    let (_, undo_btn) = find_node(&ctx, Role::Button, "撤销上次修改").unwrap();
    assert!(undo_btn.is_disabled());

    // Retry succeeds with bumped revision -> draft clears and Undo becomes enabled.
    snap["_error"] = json!("");
    let apply2 = click_control(&mut ctx, &mut target, &mut page, &snap, Role::Button, "保存绑定")
        .expect("retry should emit shortcuts.apply");
    assert_eq!(apply2.0, "shortcuts.apply");
    snap["revision"] = json!(8);
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    assert!(page.shortcut_draft("shell.command-palette.open", "windows").is_none());
    let (_, undo_btn) = find_node(&ctx, Role::Button, "撤销上次修改").unwrap();
    assert!(!undo_btn.is_disabled());

    // Failed Undo restores the undo payload so user can retry Undo cleanly.
    let undo_emit = click_control(&mut ctx, &mut target, &mut page, &snap, Role::Button, "撤销上次修改")
        .expect("undo emits shortcuts.apply");
    assert_eq!(undo_emit.0, "shortcuts.apply");
    assert_eq!(undo_emit.1["revision"], 8);
    assert_eq!(undo_emit.1["edits"][0]["reset"], true);

    snap["_error"] = json!("RPC timeout");
    render_frame(&mut ctx, &mut target, &mut page, &snap);
    let (_, undo_btn) = find_node(&ctx, Role::Button, "撤销上次修改").unwrap();
    assert!(!undo_btn.is_disabled());
}
