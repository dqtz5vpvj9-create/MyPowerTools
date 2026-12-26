use mpt_xbrd::ui_model::{PageAction, PageState, layout_tree, redact_ui_text};
use serde_json::{Value, json};

fn full_snapshot() -> Value {
    json!({
        "ok": true,
        "health": {
            "ok": true,
            "source_count": 3,
            "source_expired_count": 1,
            "source_unhealthy_count": 1
        },
        "sources": {
            "sources": [
                {
                    "source_id": "quota.mem",
                    "kind": "quota",
                    "effective_status": "ok",
                    "enabled": true,
                    "expired": false,
                    "age_s": 10,
                    "ttl_s": 300,
                    "revision": "mem-12.0-24.0-40.0-OK",
                    "changed_fields": ["quota.mem.left", "quota.mem.aux"],
                    "producer": {
                        "remote_addr": "127.0.0.1",
                        "user_agent": "reqwest"
                    }
                },
                {
                    "source_id": "quota.lab",
                    "kind": "quota",
                    "effective_status": "degraded",
                    "enabled": true,
                    "expired": true,
                    "age_s": 400,
                    "ttl_s": 300,
                    "error": "auth failed with Bearer secret-jwt-xyz https://user:pw@lab.invalid/api",
                    "capabilities": ["refresh", "disable", "log"]
                },
                {
                    "source_id": "plan.smoke",
                    "kind": "plan",
                    "effective_status": "ok",
                    "enabled": true,
                    "expired": false,
                    "age_s": 5,
                    "ttl_s": 60,
                    "capabilities": ["delete"]
                }
            ]
        },
        "units": {
            "xbrd.mem.service": {
                "status": "ok",
                "control": "http",
                "intervalSeconds": 300,
                "revision": "mem-12.0-24.0-40.0-OK",
                "stale": false,
                "triggerPending": false,
                "consecutiveFailures": 0,
                "backoffSeconds": 0,
                "error": ""
            },
            "xbrd.codex-quota.service": {
                "status": "publish-error",
                "control": "trigger-file",
                "intervalSeconds": 300,
                "revision": "codex-last-good",
                "stale": true,
                "triggerPending": true,
                "consecutiveFailures": 3,
                "backoffSeconds": 1200,
                "error": "publisher returned 401 token=super-secret-unit-token"
            }
        },
        "localQuota": {
            "readOnly": true,
            "mem": {
                "ok": true,
                "left": "12.0",
                "aux": "24.0",
                "limit": "40.0",
                "quotaStatus": "OK"
            },
            "codex": {
                "ok": true,
                "status": "degraded",
                "freshness": "stale",
                "source": "sessions-tail",
                "h5_left": "88%",
                "h5_reset": "18:30",
                "d7_left": "70%",
                "d7_reset": "2d03",
                "error": "no recent codex rate-limit event"
            }
        },
        "panel": {
            "ok": true,
            "statusFields": [{ "label": "wifi", "value": "ok" }],
            "weatherFields": [{ "label": "temp", "value": "22C" }],
            "planFields": [{ "label": "focus", "value": "Rust rewrite" }],
            "todosText": "todos 1 项：Ship Rust(P0)"
        },
        "settings": {
            "publisherUrl": "http://publisher.invalid:8080",
            "connectionTimeoutMs": 5000,
            "enableMemSource": true,
            "memIntervalSeconds": 300,
            "enableCodexSource": true,
            "codexIntervalSeconds": 300,
            "publisherUrlError": "publisherUrl invalid: URL must not embed userinfo credentials."
        }
    })
}

#[test]
fn offscreen_layout_has_no_overlaps_or_overflows_across_viewports() {
    let mut state = PageState::default();
    state.selected_source = Some("quota.mem".to_string());
    state.confirm_delete = Some("plan.smoke".to_string());
    state.set_backoff(2, 600);
    state.set_error("upstream failed with Bearer eyJ.secret.val and password=hunter2");
    state.quota_loading = true;
    let snap = full_snapshot();
    let tree = state.build(&snap);

    for width in [360.0_f32, 720.0_f32, 1280.0_f32] {
        let report = layout_tree(&tree, width);
        assert!(report.total_height > 200.0, "expected real content height at {width}");
        assert!(
            report.overlaps.is_empty(),
            "unexpected overlaps at {width}: {:?}",
            report.overlaps
        );
        assert!(
            report.overflows.is_empty(),
            "unexpected overflows at {width}: {:?}",
            report.overflows
        );
        assert!(
            report.max_right_edge <= width + 0.5,
            "right edge {} exceeded viewport {width}",
            report.max_right_edge
        );
        for btn in &report.buttons {
            assert!(btn.rect.w >= 48.0, "button {} too narrow: {}", btn.id, btn.rect.w);
            assert!(btn.rect.h >= 24.0, "button {} too short: {}", btn.id, btn.rect.h);
        }
    }

    // Narrow viewport wraps rows and is strictly taller than wide viewport.
    let narrow = layout_tree(&tree, 360.0);
    let wide = layout_tree(&tree, 1280.0);
    assert!(narrow.total_height > wide.total_height);

    // Every rendered text node is redacted.
    let joined = wide.texts.join("\n");
    for leaked in [
        "secret-jwt-xyz",
        "super-secret-unit-token",
        "eyJ.secret.val",
        "hunter2",
        "user:pw@",
    ] {
        assert!(!joined.contains(leaked), "leaked secret '{leaked}' in rendered UI");
    }
    assert!(joined.contains("<redacted>"));
    assert!(joined.contains("内存使用 · 已用 12.0G"));
    assert!(joined.contains("Codex 配额 · 5 小时剩余 88%"));
    assert!(joined.contains("暂时连接失败：已重试 2 次"));
    assert!(joined.contains("等待同步"));
    assert!(joined.contains("上报来源：127.0.0.1 · reqwest"));
    assert!(joined.contains("连接密钥：未配置"));
}

#[test]
fn offscreen_empty_and_legacy_no_capabilities_states() {
    let state = PageState::default();
    let empty_report = layout_tree(&state.build(&json!({})), 640.0);
    assert!(empty_report.overlaps.is_empty());
    assert!(empty_report.overflows.is_empty());
    let empty_text = empty_report.texts.join("\n");
    assert!(empty_text.contains("尚未读取，点击上方「读取本机配额」查看"));
    assert!(empty_text.contains("暂无来源数据"));

    let legacy = json!({
        "health": { "ok": true, "source_count": 1 },
        "sources": {
            "sources": [
                {
                    "source_id": "quota.glm",
                    "kind": "quota",
                    "effective_status": "ok",
                    "enabled": true,
                    "expired": false,
                    "age_s": 5,
                    "ttl_s": 300
                }
            ]
        }
    });
    let legacy_report = layout_tree(&state.build(&legacy), 800.0);
    assert!(legacy_report.texts.iter().any(|t| t.contains("当前面板服务为旧版本")));
    // Router control buttons must be hidden when no capabilities are declared.
    assert!(
        !legacy_report
            .buttons
            .iter()
            .any(|b| b.id.contains("quota.glm.refresh") || b.id.contains("quota.glm.delete"))
    );
}

#[test]
fn ui_interactions_emit_open_panel_quota_read_cancel_and_confirm_delete() {
    let mut state = PageState::default();
    assert_eq!(
        state.handle_button(PageAction::Emit {
            command: "xbrd.open.panel".to_string(),
            args: json!({}),
        }),
        Some(("xbrd.open.panel".to_string(), json!({})))
    );

    // User-initiated read-only quota read enters loading and surfaces cancel button.
    let read_cmd = state.handle_button(PageAction::ReadLocalQuota);
    assert_eq!(
        read_cmd,
        Some(("xbrd.quota.read".to_string(), json!({ "scope": "all" })))
    );
    assert!(state.quota_loading);
    let loading_report = layout_tree(&state.build(&json!({})), 800.0);
    assert!(
        loading_report
            .buttons
            .iter()
            .any(|b| b.id == "toolbar.cancel_quota")
    );

    // Cancel clears loading and shows honest cancelled notice.
    let cancel_cmd = state.handle_button(PageAction::CancelQuotaRead);
    assert_eq!(cancel_cmd, Some(("xbrd.quota.cancel".to_string(), json!({}))));
    assert!(!state.quota_loading && state.quota_cancelled);
    let cancelled_report = layout_tree(&state.build(&json!({})), 800.0);
    assert!(cancelled_report.texts.iter().any(|t| t.contains("已取消")));

    // Two-step delete confirmation.
    assert_eq!(
        state.handle_button(PageAction::ArmDelete("plan.smoke".to_string())),
        None
    );
    assert_eq!(state.confirm_delete.as_deref(), Some("plan.smoke"));
    assert_eq!(state.handle_button(PageAction::CancelDelete), None);
    assert!(state.confirm_delete.is_none());
    state.handle_button(PageAction::ArmDelete("plan.smoke".to_string()));
    assert_eq!(
        state.handle_button(PageAction::ConfirmDelete("plan.smoke".to_string())),
        Some((
            "xbrd.source.delete".to_string(),
            json!({ "sourceId": "plan.smoke" })
        ))
    );
    assert!(state.confirm_delete.is_none());

    // Source detail drawer toggle.
    state.handle_button(PageAction::ToggleSourceDetail("quota.mem".to_string()));
    assert_eq!(state.selected_source.as_deref(), Some("quota.mem"));
    state.handle_button(PageAction::ToggleSourceDetail("quota.mem".to_string()));
    assert!(state.selected_source.is_none());
}

#[test]
fn redact_ui_text_scrubs_credentials() {
    let scrubbed = redact_ui_text(
        "Bearer abc.def.ghi login_token=123,tok456 routerToken=rt999 https://bob:pass@example.test/p",
    );
    for secret in ["abc.def.ghi", "tok456", "rt999", "pass"] {
        assert!(!scrubbed.contains(secret), "secret '{secret}' leaked: {scrubbed}");
    }
    assert!(scrubbed.contains("https://<redacted>@example.test/p"));
}
