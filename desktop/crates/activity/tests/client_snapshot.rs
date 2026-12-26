//! Validates `desktop/apps/desktop/src/client.rs` snapshot and `Message::Log` schemas
//! against `mpt_activity::Page` (unread, timestamps, command statuses, secret redaction).

use cpui::accesskit::{Action, ActionRequest, Role, TreeId};
use cpui::{App, BaseColor, Context, FrameOutput, Offscreen, Theme, Ui};
use mpt_activity::Page;
use serde_json::{Value, json};

struct Harness { page: Page, snapshot: Value }
impl App for Harness {
    fn ui(&mut self, ui: &mut Ui<'_>) { let _ = self.page.show(ui, &self.snapshot); }
}

fn click(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, role: Role, label: &str) -> FrameOutput {
    let id = ctx.accessibility().nodes.iter()
        .find(|(_, n)| n.role() == role && n.label().is_some_and(|l| l.starts_with(label)))
        .map(|(id, _)| *id).unwrap_or_else(|| panic!("missing ({role:?}) starting with: {label}"));
    assert!(ctx.accessibility_action(ActionRequest { action: Action::Click, target_tree: TreeId::ROOT, target_node: id, data: None }));
    ctx.frame(target, app)
}

fn has_text(ctx: &Context, needle: &str) -> bool {
    ctx.accessibility().nodes.iter().any(|(_, n)| n.label().is_some_and(|s| s.contains(needle)) || n.value().is_some_and(|s| s.contains(needle)))
}

fn host_snapshot() -> Value {
    json!({
        "_route": "notifications", "_busy": false, "_error": "", "connected": true, "unread": 2, "notificationsDropped": 0,
        "notifications": [
            { "id": "n1", "title": "同步完成", "module": "file-transfer", "body": "ok", "read": true, "time": "2026-12-26 09:00:00", "level": "info" },
            { "id": "n2", "title": "连接失败 token=notif-secret", "module": "remote", "body": "pair mpt://pair/AbC_99", "read": false, "time": "", "level": "warning" },
            { "id": "n3", "title": "缺少已读字段", "module": "runner", "body": "fallback unread", "time": "2026-12-26 09:05:00", "level": "info" }
        ],
        "logs": [
            { "id": "10", "title": "audio-relay", "module": "audio-relay", "level": "error", "time": "2026-12-26 09:10:00", "message": "auth Authorization: Bearer jwt-secret api-key=key-secret" },
            { "id": 11, "title": "runner", "module": "runner", "level": "info", "time": "", "message": "{\"adminPassword\":\"json-secret\"} 认证令牌已过期" }
        ],
        "activity": [
            { "id": "inv-1", "title": "发送文件", "time": "2026-12-26 09:12:00", "module": "file-transfer", "command": "file-transfer.send", "state": "succeeded", "tool": "file-transfer", "message": "done mpt://cloud/Cl0ud_1", "level": "info" },
            { "id": "inv-2", "title": "", "time": "", "module": "", "command": "audio-relay.restart", "state": "failed", "tool": "audio-relay", "message": "timeout passwd=cmd-secret", "level": "" }
        ],
        "diagnostics": { "version": "0.2.0", "os": "Windows 11", "connected": true, "uptime": 3665, "coreMiB": 52.4, "architecture": "x86_64",
            "modules": [{ "id": "m1", "title": "Relay", "enabled": false, "state": "", "summary": "access_key=diag-secret" }] },
        "processes": [{ "name": "mpt-core", "pid": null, "memoryMiB": 52.4 }],
        "brokerAudit": [{ "id": "b1", "module": "nssm-manager", "time": "2026-12-26 09:15:00", "action": "service.start", "reason": "cookie=audit-secret", "result": "denied" }]
    })
}

#[test]
fn client_snapshot_and_log_schema_map_cleanly_and_redact_secrets() {
    let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(Theme { motion: 0.0, ..Theme::light().with_base_color(BaseColor::Slate) });
    let mut app = Harness { page: Page::default(), snapshot: host_snapshot() };
    ctx.frame(&mut target, &mut app);
    assert!(has_text(&ctx, "通知 (2)") && has_text(&ctx, "2 未读") && !has_text(&ctx, "已淘汰"));
    click(&mut ctx, &mut target, &mut app, Role::RadioButton, "未读");
    assert!(has_text(&ctx, "2026-12-26 09:05:00") && has_text(&ctx, "—"));
    let note = click(&mut ctx, &mut target, &mut app, Role::Button, "复制详情").clipboard.unwrap_or_default();
    assert!(note.contains("token=****") && note.contains("mpt://connection/****") && note.contains("[-]") && !has_text(&ctx, "notif-secret") && !has_text(&ctx, "AbC_99"));

    app.snapshot["_route"] = json!("logs");
    ctx.frame(&mut target, &mut app);
    let logs = click(&mut ctx, &mut target, &mut app, Role::Button, "复制全部").clipboard.unwrap_or_default();
    assert!(logs.contains("Bearer ****") && logs.contains("api-key=****") && logs.contains("\"adminPassword\":\"****\"") && logs.contains("认证令牌已过期") && logs.contains("[-] [info] [runner]"));
    for s in ["jwt-secret", "key-secret", "json-secret"] { assert!(!logs.contains(s) && !has_text(&ctx, s), "leaked {s}"); }

    app.snapshot["_route"] = json!("activity");
    ctx.frame(&mut target, &mut app);
    assert!(has_text(&ctx, "已完成") && has_text(&ctx, "失败") && has_text(&ctx, "audio-relay.restart"));
    let act = click(&mut ctx, &mut target, &mut app, Role::Button, "复制当前").clipboard.unwrap_or_default();
    assert!(act.contains("mpt://connection/****") && act.contains("passwd=****") && act.contains("[错误]"));
    for s in ["Cl0ud_1", "cmd-secret"] { assert!(!act.contains(s) && !has_text(&ctx, s), "leaked {s}"); }

    app.snapshot["_route"] = json!("diagnostics");
    app.snapshot["connected"] = json!(false); // simulates lib.rs Message::Offline over stale diagnostics.connected=true
    ctx.frame(&mut target, &mut app);
    assert!(has_text(&ctx, "核心未连接") && has_text(&ctx, "已禁用") && has_text(&ctx, "access_key=****") && !has_text(&ctx, "diag-secret"));
    click(&mut ctx, &mut target, &mut app, Role::Tab, "进程 (1)");
    assert!(click(&mut ctx, &mut target, &mut app, Role::Button, "复制进程列表").clipboard.unwrap_or_default().contains("mpt-core\tPID=—\tMEM=52.4 MiB\tCPU=-"));
    click(&mut ctx, &mut target, &mut app, Role::Tab, "提权审计 (1");
    let audit = click(&mut ctx, &mut target, &mut app, Role::Button, "复制详情").clipboard.unwrap_or_default();
    assert!(audit.contains("cookie=****") && !audit.contains("audit-secret"));
}
