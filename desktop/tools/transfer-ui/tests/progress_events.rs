#![cfg(feature = "ui")]

use cpui::accesskit::{Action, ActionData, ActionRequest, Role, TreeId};
use cpui::{App, Context, Offscreen, Theme, Ui};
use mpt_transfer_ui::{commands, ui::Page};
use serde_json::{Value, json};

struct Host { page: Page, snapshot: Value, emitted: Vec<(String, Value)> }
impl App for Host {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some(cmd) = self.page.show(ui, &self.snapshot) { self.emitted.push(cmd); }
    }
}

fn harness(snapshot: Value) -> (Offscreen, Context, Host) {
    let mut theme = Theme::light();
    theme.motion = 0.0;
    let host = Host { page: Page::new(), snapshot, emitted: Vec::new() };
    (Offscreen::new(960.0, 680.0, 1.0).expect("offscreen"), Context::new(theme), host)
}
fn frame(ctx: &mut Context, target: &mut Offscreen, host: &mut Host) -> Vec<(String, Value)> {
    host.emitted.clear();
    ctx.frame(target, host);
    std::mem::take(&mut host.emitted)
}
fn inspect_snap(items: Value) -> Value {
    json!({ "_command": commands::ASSISTANT_INSPECT, "_busy": false, "identity": { "id": "pc-1", "name": "PC", "linked": true, "conversationKey": "shared:s1" }, "items": items })
}
fn ev(seq: Value, topic: &str, payload: Value) -> Value { json!({ "seq": seq, "type": topic, "payload": payload }) }
fn composer_value(ctx: &mut Context) -> Option<String> {
    ctx.accessibility().nodes.iter().find(|(_, n)| n.role() == Role::MultilineTextInput).and_then(|(_, n)| n.value().map(str::to_owned))
}

#[test]
fn dedups_same_frame_and_stale_events_without_passive_loop() {
    let (mut t, mut ctx, mut h) = harness(inspect_snap(json!([])));
    let want = vec![(commands::ASSISTANT_INSPECT.to_owned(), json!({}))];
    assert!(frame(&mut ctx, &mut t, &mut h).is_empty());
    h.snapshot["_event"] = ev(json!(1), "file-transfer.assistant.changed", json!({ "reason": "transfer.progress", "coalesced": 3 }));
    assert_eq!(frame(&mut ctx, &mut t, &mut h), want);
    assert!(frame(&mut ctx, &mut t, &mut h).is_empty());
    h.snapshot = inspect_snap(json!([{ "id": "m1", "kind": "text", "text": "ok", "senderDeviceId": "pc-1", "state": "delivered", "createdAt": "2026-12-26T10:00:00Z" }]));
    h.snapshot["_event"] = ev(json!(2), "file-transfer.assistant.changed", json!({ "reason": "sync" }));
    assert!(frame(&mut ctx, &mut t, &mut h).is_empty());
    for (event, refresh) in [
        (ev(json!(0), "transfer.events.lagged", json!({ "dropped": 1 })), false),
        (ev(json!(3), "transfer.idle", json!({ "seq": 3 })), false),
        (ev(json!(4), "arbitrary.topic", json!({})), false),
        (ev(json!(5), "file-transfer.cloud.accounts.changed", json!({ "reason": "accounts" })), false),
        (ev(json!(6), "transfer.changed", json!({ "state": "sending", "done": 50, "total": 100 })), false),
        (ev(json!(6), "transfer.changed", json!({ "state": "completed", "done": 100, "total": 100 })), false),
        (ev(json!(7), "transfer.changed", json!({ "state": "completed", "done": 100, "total": 100 })), true),
        (ev(json!(8), "transfer.idle", json!({ "seq": 8 })), false),
        (ev(json!(9), "transfer.events.lagged", json!({ "dropped": 4 })), true),
        (ev(json!(10.0), "transfer.changed", json!({ "state": "sending", "done": 1.0, "total": 2.0 })), false),
        (ev(json!(11), "transfer.idle", json!({ "seq": 11 })), true),
    ] { h.snapshot["_event"] = event; assert_eq!(frame(&mut ctx, &mut t, &mut h), if refresh { want.clone() } else { vec![] }); }
}

#[test]
fn preserves_drafts_honors_busy_and_flushes_after_command_result() {
    let (mut t, mut ctx, mut h) = harness(inspect_snap(json!([])));
    let want = vec![(commands::ASSISTANT_INSPECT.to_owned(), json!({}))];
    let send = |busy: bool, e: Value| json!({ "_command": commands::ASSISTANT_SEND, "accepted": true, "itemIds": ["m1"], "_busy": busy, "_event": e });
    assert!(frame(&mut ctx, &mut t, &mut h).is_empty());
    h.snapshot = send(false, Value::Null);
    assert!(frame(&mut ctx, &mut t, &mut h).is_empty());
    let node = ctx.accessibility().nodes.iter().find(|(_, n)| n.role() == Role::MultilineTextInput).map(|(id, _)| *id).expect("composer");
    assert!(ctx.accessibility_action(ActionRequest { action: Action::SetValue, target_tree: TreeId::ROOT, target_node: node, data: Some(ActionData::Value("keep my draft".into())) }));
    assert!(frame(&mut ctx, &mut t, &mut h).is_empty());
    assert_eq!(composer_value(&mut ctx).as_deref(), Some("keep my draft"));
    let (p1, p2, p3) = (ev(json!(1), "file-transfer.assistant.changed", json!({ "reason": "transfer.progress", "coalesced": 2 })), ev(json!(2), "file-transfer.assistant.changed", json!({ "reason": "received" })), ev(json!(3), "file-transfer.assistant.changed", json!({ "reason": "transfer.progress" })));
    for (snap, expected) in [
        (send(false, p1), want.clone()),
        (send(true, p2.clone()), vec![]),
        (send(true, p2.clone()), vec![]),
        (json!({ "_command": commands::RECEIVE_START, "receiving": true, "_busy": false, "_event": p2 }), want),
        (json!({ "_command": commands::RECEIVE_START, "receiving": true, "_busy": true, "_event": p3.clone() }), vec![]),
        (json!({ "_command": commands::ASSISTANT_INSPECT, "_busy": false, "_event": p3, "identity": { "id": "pc-1", "name": "PC", "linked": true, "conversationKey": "shared:s1" }, "items": [] }), vec![]),
    ] { h.snapshot = snap; assert_eq!(frame(&mut ctx, &mut t, &mut h), expected); assert_eq!(composer_value(&mut ctx).as_deref(), Some("keep my draft")); }
}
