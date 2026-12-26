use super::*;
use cpui::accesskit::{
    Action as A11yAction, ActionData, ActionRequest, AriaCurrent, Node, NodeId, Role, Toggled,
    TreeId,
};
use cpui::{Context as FrameContext, Key, Offscreen, Shortcut};
use std::collections::{HashMap, HashSet};

const WINDOW_WIDTH: f32 = 1180.0;
const WINDOW_HEIGHT: f32 = 760.0;
const STACK_SIZE: usize = 8 * 1024 * 1024;
const MAX_TAB_STEPS: usize = 128;

fn run_workbench(
    f: impl FnOnce(
        &mut FrameContext,
        &mut Offscreen,
        &mut Desktop,
        &mut async_queue::Receiver<Action>,
    ) + Send
    + 'static,
) {
    std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let (mut app, mut queue) = super::tests::app();
            let mut theme = mpt_workspace::light_theme();
            theme.motion = 0.0;
            let mut ctx = FrameContext::new(theme);
            let mut target = Offscreen::new(WINDOW_WIDTH, WINDOW_HEIGHT, 1.0).unwrap();
            settle(&mut ctx, &mut target, &mut app);
            f(&mut ctx, &mut target, &mut app, &mut queue);
        })
        .unwrap()
        .join()
        .unwrap();
}

fn settle(ctx: &mut FrameContext, target: &mut Offscreen, app: &mut Desktop) {
    for _ in 0..2 {
        ctx.frame(target, app);
    }
}

fn press_key(ctx: &mut FrameContext, target: &mut Offscreen, app: &mut Desktop, key: Key) {
    ctx.input.push_key(key);
    ctx.frame(target, app);
}

fn press_shift_tab(ctx: &mut FrameContext, target: &mut Offscreen, app: &mut Desktop) {
    ctx.input.shift = true;
    ctx.input.push_key(Key::Tab);
    ctx.frame(target, app);
    ctx.input.shift = false;
}

fn node_of(ctx: &FrameContext, id: NodeId) -> Option<Node> {
    ctx.accessibility()
        .nodes
        .into_iter()
        .find(|(nid, _)| *nid == id)
        .map(|(_, node)| node)
}

fn subtree_ids(ctx: &FrameContext, root: NodeId) -> HashSet<NodeId> {
    let tree = ctx.accessibility();
    let by_id: HashMap<NodeId, &Node> = tree.nodes.iter().map(|(id, node)| (*id, node)).collect();
    let mut visited = HashSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        if let Some(node) = by_id.get(&id) {
            stack.extend(node.children().iter().copied());
        }
    }
    visited
}

fn navigation_landmarks(ctx: &FrameContext) -> Vec<(NodeId, Option<String>)> {
    ctx.accessibility()
        .nodes
        .iter()
        .filter(|(_, node)| node.role() == Role::Navigation)
        .map(|(id, node)| (*id, node.label().map(str::to_owned)))
        .collect()
}

fn sidebar_nav_id(ctx: &FrameContext) -> NodeId {
    navigation_landmarks(ctx)
        .into_iter()
        .find_map(|(id, label)| (label.as_deref() == Some("主导航")).then_some(id))
        .expect("missing primary sidebar navigation landmark")
}

fn breadcrumb_nav_id(ctx: &FrameContext) -> Option<NodeId> {
    navigation_landmarks(ctx)
        .into_iter()
        .find_map(|(id, label)| (label.as_deref() != Some("主导航")).then_some(id))
}

fn is_sidebar_link(ctx: &FrameContext, id: NodeId, exact_label: &str) -> bool {
    let sidebar = subtree_ids(ctx, sidebar_nav_id(ctx));
    sidebar.contains(&id)
        && node_of(ctx, id).is_some_and(|node| {
            node.role() == Role::Link && node.label() == Some(exact_label)
        })
}

fn find_sidebar_link(ctx: &FrameContext, exact_label: &str) -> NodeId {
    let sidebar = subtree_ids(ctx, sidebar_nav_id(ctx));
    ctx.accessibility()
        .nodes
        .iter()
        .find_map(|(id, node)| {
            (sidebar.contains(id)
                && node.role() == Role::Link
                && node.label() == Some(exact_label))
            .then_some(*id)
        })
        .unwrap_or_else(|| panic!("missing sidebar link {exact_label:?}"))
}

fn is_role_exact_label(ctx: &FrameContext, id: NodeId, role: Role, exact_label: &str) -> bool {
    node_of(ctx, id).is_some_and(|node| node.role() == role && node.label() == Some(exact_label))
}

fn find_node_exact(ctx: &FrameContext, role: Role, exact_label: &str) -> NodeId {
    let tree = ctx.accessibility();
    tree.nodes
        .iter()
        .find_map(|(id, node)| {
            (node.role() == role && node.label() == Some(exact_label)).then_some(*id)
        })
        .unwrap_or_else(|| {
            let matching_role: Vec<String> = tree
                .nodes
                .iter()
                .filter(|(_, node)| node.role() == role)
                .map(|(_, node)| format!("{:?}", node.label()))
                .collect();
            panic!(
                "missing node role={role:?} label={exact_label:?}; available {role:?} labels: [{}]",
                matching_role.join(", ")
            );
        })
}

fn has_role_exact_label(ctx: &FrameContext, role: Role, exact_label: &str) -> bool {
    ctx.accessibility()
        .nodes
        .iter()
        .any(|(_, node)| node.role() == role && node.label() == Some(exact_label))
}

fn has_descendant_role_label(ctx: &FrameContext, root: NodeId, role: Role, label: &str) -> bool {
    let scope = subtree_ids(ctx, root);
    ctx.accessibility().nodes.iter().any(|(id, node)| {
        scope.contains(id) && node.role() == role && node.label() == Some(label)
    })
}

fn has_descendant_text(ctx: &FrameContext, root: NodeId, text: &str) -> bool {
    let scope = subtree_ids(ctx, root);
    ctx.accessibility().nodes.iter().any(|(id, node)| {
        scope.contains(id)
            && (node.label().is_some_and(|s| s.contains(text))
                || node.value().is_some_and(|s| s.contains(text)))
    })
}

fn click_node(ctx: &mut FrameContext, target: &mut Offscreen, app: &mut Desktop, node: NodeId) {
    let accepted = ctx.accessibility_action(ActionRequest {
        action: A11yAction::Click,
        target_tree: TreeId::ROOT,
        target_node: node,
        data: None,
    });
    assert!(accepted, "click action rejected for {node:?}");
    ctx.frame(target, app);
}

fn tab_to_node(
    ctx: &mut FrameContext,
    target: &mut Offscreen,
    app: &mut Desktop,
    description: &str,
    matches: impl Fn(&FrameContext, NodeId) -> bool,
) -> NodeId {
    let start = ctx.accessibility().focus;
    if matches(ctx, start) {
        return start;
    }

    let mut seen_labels = Vec::new();
    let mut visited_forward = HashSet::new();
    visited_forward.insert(start);
    for _ in 0..MAX_TAB_STEPS {
        let prev = ctx.accessibility().focus;
        press_key(ctx, target, app, Key::Tab);
        let now = ctx.accessibility().focus;
        if matches(ctx, now) {
            return now;
        }
        if seen_labels.len() < 24
            && let Some(node) = node_of(ctx, now)
        {
            seen_labels.push(format!("{:?}({:?})", node.role(), node.label()));
        }
        if now == prev || !visited_forward.insert(now) {
            break;
        }
    }

    let mut visited_backward = HashSet::new();
    visited_backward.insert(ctx.accessibility().focus);
    for _ in 0..MAX_TAB_STEPS {
        let prev = ctx.accessibility().focus;
        press_shift_tab(ctx, target, app);
        let now = ctx.accessibility().focus;
        if matches(ctx, now) {
            return now;
        }
        if now == prev || !visited_backward.insert(now) {
            break;
        }
    }

    panic!(
        "keyboard traversal did not reach {description}; forward sample: [{}]",
        seen_labels.join(", ")
    );
}

fn sidebar_section_header_y0(ctx: &FrameContext, section: &str) -> f64 {
    let sidebar = subtree_ids(ctx, sidebar_nav_id(ctx));
    ctx.accessibility()
        .nodes
        .iter()
        .find_map(|(id, node)| {
            if !sidebar.contains(id) || node.role() == Role::Link {
                return None;
            }
            let text_match = node.label() == Some(section) || node.value() == Some(section);
            text_match.then(|| node.bounds().expect("section header must have bounds").y0)
        })
        .unwrap_or_else(|| panic!("missing sidebar section header {section:?}"))
}

fn sidebar_links_between_y(ctx: &FrameContext, top_y: f64, bottom_y: f64) -> Vec<String> {
    let sidebar = subtree_ids(ctx, sidebar_nav_id(ctx));
    let mut links: Vec<(f64, String)> = ctx
        .accessibility()
        .nodes
        .iter()
        .filter_map(|(id, node)| {
            if !sidebar.contains(id) || node.role() != Role::Link {
                return None;
            }
            let bounds = node.bounds()?;
            if bounds.y0 > top_y && bounds.y0 < bottom_y {
                Some((bounds.y0, node.label()?.to_owned()))
            } else {
                None
            }
        })
        .collect();
    links.sort_by(|a, b| a.0.total_cmp(&b.0));
    links.into_iter().map(|(_, label)| label).collect()
}

fn sidebar_favorites_and_recent(ctx: &FrameContext) -> (Vec<String>, Vec<String>) {
    let favorites_y = sidebar_section_header_y0(ctx, "收藏");
    let recent_y = sidebar_section_header_y0(ctx, "最近");
    let system_y = node_of(ctx, find_sidebar_link(ctx, "系统状态"))
        .unwrap()
        .bounds()
        .expect("system link must have bounds")
        .y0;
    assert!(
        favorites_y < recent_y && recent_y < system_y,
        "unexpected sidebar section geometry: favorites={favorites_y}, recent={recent_y}, system={system_y}"
    );
    (
        sidebar_links_between_y(ctx, favorites_y, recent_y),
        sidebar_links_between_y(ctx, recent_y, system_y),
    )
}

fn home_quick_action_labels(ctx: &FrameContext) -> Vec<String> {
    let mut tiles: Vec<(f64, f64, String)> = ctx
        .accessibility()
        .nodes
        .iter()
        .filter_map(|(_, node)| {
            if node.role() != Role::Button {
                return None;
            }
            let label = node.label()?;
            if !label.starts_with("打开 ") || label == "打开命令面板" {
                return None;
            }
            let bounds = node.bounds()?;
            Some((bounds.y0, bounds.x0, label.to_owned()))
        })
        .collect();
    tiles.sort_by(|a, b| {
        if (a.0 - b.0).abs() < 4.0 {
            a.1.total_cmp(&b.1)
        } else {
            a.0.total_cmp(&b.0)
        }
    });
    tiles.into_iter().map(|(_, _, label)| label).collect()
}

#[test]
fn workbench_keyboard_opens_and_returns() {
    run_workbench(|ctx, target, app, queue| {
        assert_eq!(app.key(), "home");
        assert_eq!(navigation_landmarks(ctx).len(), 1);
        assert_eq!(
            node_of(ctx, find_sidebar_link(ctx, "工作台"))
                .unwrap()
                .aria_current(),
            Some(AriaCurrent::Page)
        );

        // Navigate from Home to the tool catalog via Tab + Enter on the sidebar link.
        tab_to_node(ctx, target, app, "sidebar link 全部工具", |ctx, id| {
            is_sidebar_link(ctx, id, "全部工具")
        });
        press_key(ctx, target, app, Key::Enter);
        settle(ctx, target, app);
        assert_eq!(app.key(), "tools");
        assert!(
            queue.try_recv().is_err(),
            "opening the tool catalog must not dispatch tool commands"
        );
        assert_eq!(
            node_of(ctx, find_sidebar_link(ctx, "全部工具"))
                .unwrap()
                .aria_current(),
            Some(AriaCurrent::Page)
        );
        assert_eq!(
            node_of(ctx, find_sidebar_link(ctx, "工作台"))
                .unwrap()
                .aria_current(),
            None
        );

        // Focus catalog search with Cmd/Ctrl+F, enter a tool name, and submit with Enter.
        ctx.input.push_shortcut(Shortcut::command('f'));
        ctx.frame(target, app);
        let search_id = find_node_exact(ctx, Role::TextInput, "搜索工具");
        assert_eq!(ctx.accessibility().focus, search_id);
        assert!(ctx.accessibility_action(ActionRequest {
            action: A11yAction::SetValue,
            target_tree: TreeId::ROOT,
            target_node: search_id,
            data: Some(ActionData::Value("远程命令".into())),
        }));
        ctx.frame(target, app);
        press_key(ctx, target, app, Key::Enter);

        let remote_primary = mpt_catalog::find("remote-commands").unwrap().primary.as_str();
        assert_eq!(app.key(), "remote-commands");
        assert_eq!(app.current.page, remote_primary);
        let opened = queue.try_recv().expect("expected opened action");
        assert_eq!(opened.command, "opened");
        assert_eq!(opened.args["id"], "remote-commands");
        let first_read = queue
            .try_recv()
            .expect("expected initial read for remote-commands");
        assert_eq!(first_read.command, "remote-commands.workspace.load");
        assert!(queue.try_recv().is_err());

        settle(ctx, target, app);
        assert!(app.local.contains_key("remote-commands"));
        assert_eq!(
            node_of(ctx, find_sidebar_link(ctx, "远程命令"))
                .unwrap()
                .aria_current(),
            Some(AriaCurrent::Page)
        );
        let remote_crumb =
            breadcrumb_nav_id(ctx).expect("missing breadcrumb navigation on remote-commands");
        assert!(has_descendant_role_label(
            ctx,
            remote_crumb,
            Role::Link,
            "全部工具"
        ));
        assert!(has_descendant_text(ctx, remote_crumb, "远程命令"));

        // Return to Home via keyboard traversal to the sidebar link.
        tab_to_node(ctx, target, app, "sidebar link 工作台", |ctx, id| {
            is_sidebar_link(ctx, id, "工作台")
        });
        press_key(ctx, target, app, Key::Enter);
        settle(ctx, target, app);
        assert_eq!(app.key(), "home");
        assert_eq!(navigation_landmarks(ctx).len(), 1);
        assert_eq!(
            node_of(ctx, find_sidebar_link(ctx, "工作台"))
                .unwrap()
                .aria_current(),
            Some(AriaCurrent::Page)
        );
        assert_eq!(
            node_of(ctx, find_sidebar_link(ctx, "远程命令"))
                .unwrap()
                .aria_current(),
            None
        );

        // Open a second actual tool from the Home quick-action grid with Space.
        tab_to_node(
            ctx,
            target,
            app,
            "quick action tile 打开 ADB 端口转发",
            |ctx, id| is_role_exact_label(ctx, id, Role::Button, "打开 ADB 端口转发"),
        );
        press_key(ctx, target, app, Key::Space);

        let adb_primary = mpt_catalog::find("adb-forwarder").unwrap().primary.as_str();
        assert_eq!(app.key(), "adb-forwarder");
        assert_eq!(app.current.page, adb_primary);
        let opened = queue.try_recv().expect("expected opened action");
        assert_eq!(opened.command, "opened");
        assert_eq!(opened.args["id"], "adb-forwarder");
        let first_read = queue
            .try_recv()
            .expect("expected initial read for adb-forwarder");
        assert_eq!(first_read.command, "adb-forwarder.state");
        assert!(queue.try_recv().is_err());

        settle(ctx, target, app);
        assert!(app.local.contains_key("adb-forwarder"));
        assert_eq!(
            node_of(ctx, find_sidebar_link(ctx, "ADB 端口转发"))
                .unwrap()
                .aria_current(),
            Some(AriaCurrent::Page)
        );
        let adb_crumb =
            breadcrumb_nav_id(ctx).expect("missing breadcrumb navigation on adb-forwarder");
        assert!(has_descendant_role_label(
            ctx,
            adb_crumb,
            Role::Link,
            "全部工具"
        ));
        assert!(has_descendant_text(ctx, adb_crumb, "ADB 端口转发"));

        // Toggle the command palette open and closed with Cmd/Ctrl+K; return keeps the tool route.
        ctx.input.push_shortcut(Shortcut::command('k'));
        ctx.frame(target, app);
        assert_eq!(app.key(), "palette");
        settle(ctx, target, app);
        ctx.input.push_shortcut(Shortcut::command('k'));
        ctx.frame(target, app);
        assert_eq!(app.key(), "adb-forwarder");
        assert_eq!(app.current.page, adb_primary);
        let reopened = queue
            .try_recv()
            .expect("expected opened action when returning from palette");
        assert_eq!(reopened.command, "opened");
        assert_eq!(reopened.args["id"], "adb-forwarder");
        assert!(
            queue.try_recv().is_err(),
            "pending first read must not be duplicated on palette return"
        );
        settle(ctx, target, app);

        // Return to the tool catalog via keyboard and clear the lingering query with Escape.
        tab_to_node(ctx, target, app, "sidebar link 全部工具", |ctx, id| {
            is_sidebar_link(ctx, id, "全部工具")
        });
        press_key(ctx, target, app, Key::Enter);
        settle(ctx, target, app);
        assert_eq!(app.key(), "tools");
        assert_eq!(navigation_landmarks(ctx).len(), 1);
        assert_eq!(
            node_of(ctx, find_sidebar_link(ctx, "全部工具"))
                .unwrap()
                .aria_current(),
            Some(AriaCurrent::Page)
        );
        assert!(has_role_exact_label(ctx, Role::Button, "打开 远程命令"));
        assert!(!has_role_exact_label(ctx, Role::Button, "打开 粘贴图片"));
        press_key(ctx, target, app, Key::Escape);
        settle(ctx, target, app);
        assert!(has_role_exact_label(ctx, Role::Button, "打开 粘贴图片"));
    });
}

#[test]
fn workbench_favorite_and_recent_ordering_visible_in_ui() {
    run_workbench(|ctx, target, app, queue| {
        // Initial sidebar sections: favorites precede recent, and favorited file-transfer is not
        // duplicated under recent.
        let (favorites, recent) = sidebar_favorites_and_recent(ctx);
        assert_eq!(
            favorites,
            vec!["文件互传", "远程通知", "ScreenEase 显示器"]
        );
        assert_eq!(recent, vec!["ADB 端口转发", "远程命令"]);

        // Initial Home quick-action reading order matches favorites then deduplicated recent.
        // The 6th ready filler differs between Windows and macOS, so check the first 5 tiles.
        let quick = home_quick_action_labels(ctx);
        assert!(quick.len() >= 6);
        assert_eq!(
            &quick[..5],
            &[
                "打开 文件互传",
                "打开 远程通知",
                "打开 ScreenEase 显示器",
                "打开 ADB 端口转发",
                "打开 远程命令",
            ]
        );

        // Open the catalog and toggle favorites through the real star buttons and core replies.
        let tools_link = find_sidebar_link(ctx, "全部工具");
        click_node(ctx, target, app, tools_link);
        settle(ctx, target, app);
        assert_eq!(app.key(), "tools");

        let star_remote = find_node_exact(ctx, Role::Button, "收藏 远程命令");
        assert_eq!(
            node_of(ctx, star_remote).unwrap().toggled(),
            Some(Toggled::False)
        );
        click_node(ctx, target, app, star_remote);
        let add_fav = queue.try_recv().expect("expected favorite add action");
        assert_eq!(add_fav.command, "favorite");
        assert_eq!(
            add_fav.args,
            json!({"id": "remote-commands", "favorite": true})
        );
        app.receive(Message::Reply(
            add_fav,
            Ok(json!({
                "favorites": ["file-transfer", "remote-notifications", "screenease", "remote-commands"]
            })),
        ));
        settle(ctx, target, app);

        let unstar_transfer = find_node_exact(ctx, Role::Button, "取消收藏 文件互传");
        assert_eq!(
            node_of(ctx, unstar_transfer).unwrap().toggled(),
            Some(Toggled::True)
        );
        click_node(ctx, target, app, unstar_transfer);
        let remove_fav = queue.try_recv().expect("expected favorite remove action");
        assert_eq!(remove_fav.command, "favorite");
        assert_eq!(
            remove_fav.args,
            json!({"id": "file-transfer", "favorite": false})
        );
        app.receive(Message::Reply(
            remove_fav,
            Ok(json!({
                "favorites": ["remote-notifications", "screenease", "remote-commands"]
            })),
        ));
        settle(ctx, target, app);

        assert_eq!(
            node_of(ctx, find_node_exact(ctx, Role::Button, "取消收藏 远程命令"))
                .unwrap()
                .toggled(),
            Some(Toggled::True)
        );
        assert_eq!(
            node_of(ctx, find_node_exact(ctx, Role::Button, "收藏 文件互传"))
                .unwrap()
                .toggled(),
            Some(Toggled::False)
        );

        // Favorites currently render in catalog order (remote-commands precedes
        // remote-notifications and screenease), even though data["favorites"] lists it last.
        // Unfavorited file-transfer reappears under recent after adb-forwarder.
        let (favorites, recent) = sidebar_favorites_and_recent(ctx);
        assert_eq!(
            favorites,
            vec!["远程命令", "远程通知", "ScreenEase 显示器"]
        );
        assert_eq!(recent, vec!["ADB 端口转发", "文件互传"]);

        // Home quick-action reading order reflects the updated favorite and recent sections.
        let home_link = find_sidebar_link(ctx, "工作台");
        click_node(ctx, target, app, home_link);
        settle(ctx, target, app);
        let quick = home_quick_action_labels(ctx);
        assert!(quick.len() >= 6);
        assert_eq!(
            &quick[..5],
            &[
                "打开 远程命令",
                "打开 远程通知",
                "打开 ScreenEase 显示器",
                "打开 ADB 端口转发",
                "打开 文件互传",
            ]
        );

        // Open paste-image from the catalog and apply an updated recent list from the core reply.
        let tools_link = find_sidebar_link(ctx, "全部工具");
        click_node(ctx, target, app, tools_link);
        settle(ctx, target, app);
        let open_paste = find_node_exact(ctx, Role::Button, "打开 粘贴图片");
        click_node(ctx, target, app, open_paste);
        assert_eq!(app.key(), "paste-image");
        let opened = queue.try_recv().expect("expected opened action");
        assert_eq!(opened.command, "opened");
        assert_eq!(opened.args["id"], "paste-image");
        let first_read = queue
            .try_recv()
            .expect("expected initial read for paste-image");
        assert_eq!(first_read.command, "paste-image.inspect");
        assert!(queue.try_recv().is_err());

        app.receive(Message::Reply(
            opened,
            Ok(json!({
                "recent": ["paste-image", "file-transfer", "adb-forwarder", "remote-commands"]
            })),
        ));
        settle(ctx, target, app);

        // Sidebar recent strictly follows data["recent"] order while excluding favorited tools.
        let (favorites, recent) = sidebar_favorites_and_recent(ctx);
        assert_eq!(
            favorites,
            vec!["远程命令", "远程通知", "ScreenEase 显示器"]
        );
        assert_eq!(recent, vec!["粘贴图片", "文件互传", "ADB 端口转发"]);

        // Return to Home: all 6 quick-action tiles now come deterministically from favorites
        // followed by deduplicated recent on both Windows and macOS.
        let home_link = find_sidebar_link(ctx, "工作台");
        click_node(ctx, target, app, home_link);
        settle(ctx, target, app);
        let quick = home_quick_action_labels(ctx);
        assert!(quick.len() >= 6);
        assert_eq!(
            &quick[..6],
            &[
                "打开 远程命令",
                "打开 远程通知",
                "打开 ScreenEase 显示器",
                "打开 粘贴图片",
                "打开 文件互传",
                "打开 ADB 端口转发",
            ]
        );
    });
}
