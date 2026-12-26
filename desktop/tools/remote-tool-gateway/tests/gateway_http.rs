#![cfg(feature = "backend")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{GatewayHarness, http_request, long_running_exec, make_command, send_raw_http, wait_for_terminal};
use mpt_remote_tool_gateway::{
    HostCancellation, HostExecutionEvent,
    http::ControlHttpListener,
    wire::{self, ControlInvocationResult, ControlResponse, error_codes},
};
use serde_json::json;
use tokio::net::TcpListener;

#[tokio::test]
async fn listener_is_off_by_default_and_stops_accepting_after_stop() {
    let harness = GatewayHarness::start(false).await;
    assert!(!harness.service.listener_running().await);
    assert!(harness.service.listener_message().await.contains("监听未开启"));

    let describe = harness
        .service
        .describe(false, false, tokio_util::sync::CancellationToken::new())
        .await;
    assert_eq!(describe["listener"]["running"], false);

    harness.service.start_listener("127.0.0.1", 0).await.unwrap();
    assert!(harness.service.listener_running().await);
    let port = harness.port().await;
    assert!(port > 0);

    harness.service.stop_listener().await;
    assert!(!harness.service.listener_running().await);
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn conflicting_rebind_preserves_working_endpoint() {
    let harness = GatewayHarness::start(true).await;
    let working_port = harness.port().await;
    let occupied = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let conflict = occupied.local_addr().unwrap().port();

    assert!(harness.service.start_listener("127.0.0.1", conflict).await.is_err());
    assert_eq!(harness.port().await, working_port);
    let reply = harness.get("", wire::CATALOG_PATH).await;
    assert_eq!(reply.status, 401);
    harness.shutdown().await;
}

#[tokio::test]
async fn listener_refuses_lan_wildcard_low_and_file_transfer_ports() {
    let harness = GatewayHarness::start(false).await;
    for (addr, port) in [
        ("192.168.1.10", 49541),
        ("0.0.0.0", 49541),
        ("127.0.0.1", wire::FILE_TRANSFER_PORT),
        ("127.0.0.1", 80),
    ] {
        assert!(
            harness.service.start_listener(addr, port).await.is_err(),
            "should reject {addr}:{port}"
        );
    }
    assert!(!harness.service.listener_running().await);
    harness.shutdown().await;
}

#[tokio::test]
async fn peer_outside_tailnet_is_refused_before_handler_runs() {
    let handled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h_counter = Arc::clone(&handled);
    let listener = ControlHttpListener::start(
        "127.0.0.1".parse().unwrap(),
        0,
        false,
        Arc::new(move |_, _| {
            h_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { ControlResponse::json(200, "{}".to_owned()) })
        }),
    )
    .await
    .unwrap();
    let port = listener.local_addr().port();
    let reply = http_request(port, "GET", wire::CATALOG_PATH, "x", "").await;
    assert_eq!(reply.status, 403);
    assert_eq!(reply.error_code(), error_codes::FORBIDDEN_PEER);
    assert_eq!(handled.load(std::sync::atomic::Ordering::SeqCst), 0);
    listener.stop().await;
}

#[tokio::test]
async fn missing_wrong_foreign_pairing_and_revoked_tokens_are_rejected() {
    let harness = GatewayHarness::start(true).await;
    harness.bridge.with_simple_command("demo.status", "demo", "状态");
    let (grant_id, token, _) = harness.grant("手机 A", &["demo.status"], false).await;

    assert_eq!(harness.get("", wire::CATALOG_PATH).await.status, 401);
    assert_eq!(harness.get(&"a".repeat(48), wire::CATALOG_PATH).await.status, 401);
    assert_eq!(
        harness
            .get("deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef", wire::CATALOG_PATH)
            .await
            .status,
        401
    );

    let other = GatewayHarness::start(true).await;
    let (_, other_token, _) = other.grant("手机 B", &["demo.status"], false).await;
    assert_eq!(harness.get(&other_token, wire::CATALOG_PATH).await.status, 401);

    harness
        .service
        .revoke_grant(&grant_id, tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let revoked = harness.get(&token, wire::CATALOG_PATH).await;
    assert_eq!(revoked.status, 401);
    assert_eq!(revoked.error_code(), error_codes::UNAUTHORIZED);

    other.shutdown().await;
    harness.shutdown().await;
}

#[tokio::test]
async fn catalog_is_grant_scoped_and_management_commands_are_never_allowed() {
    let harness = GatewayHarness::start(true).await;
    harness
        .bridge
        .with_tool("input-monitor", "input-monitor", "休息提醒")
        .with_tool("remote-tool-gateway", "remote-tool-gateway", "远程工具访问")
        .with_simple_command("input-monitor.status", "input-monitor", "查看状态")
        .with_simple_command("input-monitor.pause", "input-monitor", "暂停提醒")
        .with_simple_command("remote-tool-gateway.grant.revoke", "remote-tool-gateway", "撤销授权");
    let (_, token, _) = harness
        .grant("手机", &["input-monitor.status", "remote-tool-gateway.grant.revoke"], false)
        .await;

    let reply = harness.get(&token, wire::CATALOG_PATH).await;
    assert_eq!(reply.status, 200);
    let catalog = reply.json();
    assert_eq!(catalog["device"]["name"], "测试电脑");
    assert_eq!(catalog["device"]["platform"], "windows");

    let cmds = catalog["commands"].as_array().unwrap();
    let find = |id: &str| cmds.iter().find(|c| c["commandId"] == id).unwrap();
    assert_eq!(find("input-monitor.status")["allowed"], true);
    assert_eq!(find("input-monitor.pause")["allowed"], false);
    assert!(find("input-monitor.pause")["notAllowedReason"].as_str().unwrap().contains("未加入"));
    assert_eq!(find("remote-tool-gateway.grant.revoke")["allowed"], false);
    assert!(find("remote-tool-gateway.grant.revoke")["notAllowedReason"].as_str().unwrap().contains("网关自身"));
    harness.shutdown().await;
}

#[tokio::test]
async fn unauthorized_unknown_and_management_commands_do_not_execute() {
    let harness = GatewayHarness::start(true).await;
    harness
        .bridge
        .with_simple_command("demo.status", "demo", "状态")
        .with_simple_command("demo.restart", "demo", "重启")
        .with_simple_command("remote-tool-gateway.grant.revoke", "remote-tool-gateway", "撤销");
    let (_, token, _) = harness
        .grant("手机", &["demo.status", "remote-tool-gateway.grant.revoke"], false)
        .await;

    let r1 = harness.submit(&token, "inv-unknown-0001", "demo.missing", json!({})).await;
    assert_eq!(r1.status, 404);
    assert_eq!(r1.error_code(), error_codes::COMMAND_NOT_FOUND);

    let r2 = harness.submit(&token, "inv-denied-0001", "demo.restart", json!({})).await;
    assert_eq!(r2.status, 403);
    assert_eq!(r2.error_code(), error_codes::COMMAND_NOT_AUTHORIZED);

    let r3 = harness
        .submit(&token, "inv-manage-0001", "remote-tool-gateway.grant.revoke", json!({}))
        .await;
    assert_eq!(r3.status, 403);
    assert_eq!(r3.error_code(), error_codes::FORBIDDEN);
    assert_eq!(harness.bridge.exec_count(), 0);
    harness.shutdown().await;
}

#[tokio::test]
async fn authorized_command_bounds_unicode_summary_and_keeps_real_failure() {
    let harness = GatewayHarness::start(true).await;
    harness.bridge.with_simple_command("demo.huge", "demo", "大响应");
    harness.bridge.with_simple_command("demo.fail", "demo", "失败");
    harness.bridge.set_exec_handler(Arc::new(|inv, cmd, _, events, _| {
        Box::pin(async move {
            if cmd == "demo.huge" {
                let huge = "好".repeat(wire::MAX_SUMMARY_LENGTH * 3);
                events.emit(HostExecutionEvent {
                    invocation_id: inv.clone(),
                    command_id: cmd,
                    state: "succeeded".to_owned(),
                    message: huge.clone(),
                    terminal: true,
                    final_response: Some(ControlInvocationResult {
                        invocation_id: inv,
                        state: "succeeded".to_owned(),
                        summary: huge,
                        log_cursor: "c".repeat(900),
                        error_code: String::new(),
                        error_message: String::new(),
                        retryable: false,
                        error_details: None,
                    }),
                });
            } else {
                events.emit(HostExecutionEvent {
                    invocation_id: inv.clone(),
                    command_id: cmd,
                    state: "failed".to_owned(),
                    message: "真实失败原因".to_owned(),
                    terminal: true,
                    final_response: Some(ControlInvocationResult {
                        invocation_id: inv,
                        state: "failed".to_owned(),
                        summary: String::new(),
                        log_cursor: String::new(),
                        error_code: "demo.failed".to_owned(),
                        error_message: "真实失败原因".to_owned(),
                        retryable: true,
                        error_details: None,
                    }),
                });
            }
            Ok(())
        })
    }));
    let (_, token, _) = harness.grant("手机", &["demo.huge", "demo.fail"], false).await;

    let ok_reply = harness.submit(&token, "inv-huge-000001", "demo.huge", json!({})).await;
    assert_eq!(ok_reply.status, 200);
    let ok_body = ok_reply.json();
    assert_eq!(ok_body["state"], "succeeded");
    assert!(ok_body["result"]["summary"].as_str().unwrap().chars().count() <= wire::MAX_SUMMARY_LENGTH);
    assert!(ok_body["message"].as_str().unwrap().chars().count() <= wire::MAX_MESSAGE_LENGTH);

    let fail_reply = harness.submit(&token, "inv-fail-000001", "demo.fail", json!({})).await;
    assert_eq!(fail_reply.status, 200);
    let fail_body = fail_reply.json();
    assert_eq!(fail_body["terminal"], true);
    assert_eq!(fail_body["state"], "failed");
    assert_eq!(fail_body["result"]["errorCode"], "demo.failed");
    assert_eq!(fail_body["result"]["errorMessage"], "真实失败原因");
    assert_eq!(fail_body["result"]["retryable"], true);
    harness.shutdown().await;
}

#[tokio::test]
async fn duplicate_invocation_executes_once_and_cross_grant_returns_409_or_404() {
    let harness = GatewayHarness::start(true).await;
    harness.bridge.with_simple_command("demo.status", "demo", "状态");
    harness.bridge.with_simple_command("demo.long", "demo", "长任务");
    let (_, token_a, _) = harness.grant("手机 A", &["demo.status", "demo.long"], false).await;
    let (_, token_b, _) = harness.grant("手机 B", &["demo.status", "demo.long"], false).await;

    let first = harness.submit(&token_a, "inv-dup-0000001", "demo.status", json!({})).await;
    let second = harness.submit(&token_a, "inv-dup-0000001", "demo.status", json!({})).await;
    assert_eq!(first.status, 200);
    assert_eq!(second.status, 200);
    assert_eq!(harness.bridge.exec_count(), 1);

    let changed_cmd = harness.submit(&token_a, "inv-dup-0000001", "demo.long", json!({})).await;
    assert_eq!(changed_cmd.status, 409);
    assert_eq!(changed_cmd.error_code(), error_codes::INVOCATION_EXISTS);
    let changed_args = harness
        .submit(&token_a, "inv-dup-0000001", "demo.status", json!({ "k": 1 }))
        .await;
    assert_eq!(changed_args.status, 409);
    assert_eq!(changed_args.error_code(), error_codes::INVOCATION_EXISTS);
    assert_eq!(harness.bridge.exec_count(), 1);

    let conflict = harness.submit(&token_b, "inv-dup-0000001", "demo.status", json!({})).await;
    assert_eq!(conflict.status, 409);
    assert_eq!(conflict.error_code(), error_codes::INVOCATION_EXISTS);
    assert_eq!(harness.bridge.exec_count(), 1);

    harness.bridge.set_exec_handler(long_running_exec());
    let long = harness.submit(&token_a, "inv-cross-000001", "demo.long", json!({})).await;
    assert_eq!(long.status, 202);

    let foreign_read = harness.get(&token_b, "/mpt-control/v1/invocations/inv-cross-000001").await;
    assert_eq!(foreign_read.status, 404);
    assert_eq!(foreign_read.error_code(), error_codes::NOT_FOUND);
    let foreign_cancel = harness
        .post(&token_b, "/mpt-control/v1/invocations/inv-cross-000001/cancel", "")
        .await;
    assert_eq!(foreign_cancel.status, 404);
    assert_eq!(foreign_cancel.error_code(), error_codes::NOT_FOUND);

    let own_read = harness.get(&token_a, "/mpt-control/v1/invocations/inv-cross-000001").await;
    assert_eq!(own_read.status, 200);
    harness.shutdown().await;
}

#[tokio::test]
async fn cancel_running_and_revoke_cancel_active_invocations() {
    let harness = GatewayHarness::start(true).await;
    harness.bridge.with_simple_command("demo.long", "demo", "长任务");
    harness.bridge.set_exec_handler(long_running_exec());
    harness.bridge.set_cancel_handler(Arc::new(|inv| {
        Ok(HostCancellation {
            accepted: true,
            invocation_id: inv,
            state: "cancelling".to_owned(),
            message: "运行时已接受取消。".to_owned(),
        })
    }));
    let (grant_id, token, _) = harness.grant("手机", &["demo.long"], false).await;

    let sub = harness.submit(&token, "inv-cancel-00001", "demo.long", json!({})).await;
    assert_eq!(sub.status, 202);

    let cancel = harness
        .post(&token, "/mpt-control/v1/invocations/inv-cancel-00001/cancel", "")
        .await;
    assert_eq!(cancel.status, 200);
    let cbody = cancel.json();
    assert_eq!(cbody["accepted"], true);
    assert_eq!(cbody["cancelAccepted"], true);
    assert_eq!(cbody["state"], "cancelling");
    assert_eq!(cbody["terminal"], false);

    let final_inv = wait_for_terminal(&harness, &token, "inv-cancel-00001", Duration::from_secs(6)).await;
    assert_eq!(final_inv["state"], "cancelled");

    let again = harness
        .post(&token, "/mpt-control/v1/invocations/inv-cancel-00001/cancel", "")
        .await
        .json();
    assert_eq!(again["accepted"], false);
    assert_eq!(again["cancelAccepted"], false);
    assert_eq!(again["terminal"], true);

    // Revoke cancels another active invocation.
    let sub2 = harness.submit(&token, "inv-revoke-00001", "demo.long", json!({})).await;
    assert_eq!(sub2.status, 202);
    let revoked = harness
        .service
        .revoke_grant(&grant_id, tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(revoked["cancelledInvocations"], 1);
    assert_eq!(harness.get(&token, wire::CATALOG_PATH).await.status, 401);
    let final2 = wait_for_terminal(&harness, &token, "inv-revoke-00001", Duration::from_secs(6)).await;
    assert_eq!(final2["state"], "cancelled");
    harness.shutdown().await;
}

#[tokio::test]
async fn request_bounds_chunked_traversal_and_malformed_inputs_are_rejected() {
    let harness = GatewayHarness::start(true).await;
    harness.bridge.with_simple_command("demo.status", "demo", "状态");
    let (_, token, _) = harness.grant("手机", &["demo.status"], false).await;
    let port = harness.port().await;

    let huge = "x".repeat(wire::MAX_REQUEST_BYTES + 1024);
    let large = harness.post(&token, wire::INVOCATIONS_PATH, &huge).await;
    assert_eq!(large.status, 413);
    assert_eq!(large.error_code(), error_codes::PAYLOAD_TOO_LARGE);

    assert_eq!(harness.post(&token, wire::INVOCATIONS_PATH, "not json").await.status, 400);
    assert_eq!(harness.submit(&token, "bad id/with%chars", "demo.status", json!({})).await.status, 400);
    assert_eq!(harness.submit(&token, &"a".repeat(65), "demo.status", json!({})).await.status, 400);
    assert_eq!(harness.submit(&token, "1", "demo.status", json!({})).await.status, 200);
    assert_eq!(harness.post(&token, wire::CATALOG_PATH, "").await.status, 405);
    assert_eq!(harness.get(&token, "/mpt-control/v1/nope").await.status, 404);

    let chunked = format!(
        "POST /mpt-control/v1/invocations HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
    );
    assert_eq!(send_raw_http(port, chunked.as_bytes()).await.status, 400);

    let traversal = format!(
        "GET /mpt-control/v1/../secret HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    assert_eq!(send_raw_http(port, traversal.as_bytes()).await.status, 400);

    let dup_cl = format!(
        "POST /mpt-control/v1/invocations HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\n{{}}"
    );
    assert_eq!(send_raw_http(port, dup_cl.as_bytes()).await.status, 400);

    let signed_cl = format!(
        "POST /mpt-control/v1/invocations HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: +2\r\n\r\n{{}}"
    );
    assert_eq!(send_raw_http(port, signed_cl.as_bytes()).await.status, 400);

    assert_eq!(harness.bridge.exec_count(), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn tokens_and_secret_arguments_never_reach_inspect_grants_or_audit() {
    let harness = GatewayHarness::start(true).await;
    harness
        .bridge
        .with_command(make_command("demo.rotate", "demo", "轮换", "danger", false, &[], None));
    let (grant_id, token, _) = harness.grant("手机", &["demo.rotate"], false).await;

    let sub = harness
        .submit(
            &token,
            "inv-secret-0001",
            "demo.rotate",
            json!({ "adminPassword": "hunter2-secret", "note": "hello" }),
        )
        .await;
    assert_eq!(sub.status, 202);
    assert_eq!(sub.json()["state"], "awaiting-confirmation");

    let describe = harness
        .service
        .describe(true, false, tokio_util::sync::CancellationToken::new())
        .await;
    let desc_text = describe.to_string();
    assert!(!desc_text.contains(&token));
    assert!(!desc_text.contains("hunter2-secret"));
    assert!(describe["pending"][0]["argsSummary"].as_str().unwrap().contains("****"));

    harness.service.audit.flush().await;
    let grants_text = tokio::fs::read_to_string(harness.temp.path().join("grants.json")).await.unwrap();
    assert!(!grants_text.contains(&token));
    assert!(grants_text.contains(&grant_id));
    assert!(!grants_text.contains("hunter2-secret"));

    let audit_text = tokio::fs::read_to_string(harness.temp.path().join("audit.jsonl")).await.unwrap();
    assert!(!audit_text.contains(&token));
    assert!(!audit_text.contains("hunter2-secret"));

    // Only confirmation.claim returns raw args.
    let claimed = harness
        .service
        .claim_confirmation("inv-secret-0001", tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(claimed["args"]["adminPassword"], "hunter2-secret");
    harness.shutdown().await;
}

#[tokio::test]
async fn idle_gateway_performs_no_background_work() {
    let harness = GatewayHarness::start(true).await;
    let audit_before = harness.service.audit.recent(200).len();
    let inv_before = harness.service.invocations.recent(50).len();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(harness.service.audit.recent(200).len(), audit_before);
    assert_eq!(harness.service.invocations.recent(50).len(), inv_before);
    assert_eq!(harness.bridge.exec_count(), 0);
    harness.shutdown().await;
}

#[tokio::test]
async fn connection_budget_returns_503_busy_when_exhausted() {
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let release = tokio_util::sync::CancellationToken::new();
    let e2 = Arc::clone(&entered);
    let r2 = release.clone();
    let listener = ControlHttpListener::start(
        "127.0.0.1".parse().unwrap(),
        0,
        true,
        Arc::new(move |_, _| {
            let e = Arc::clone(&e2);
            let r = r2.clone();
            Box::pin(async move {
                e.add_permits(1);
                r.cancelled().await;
                ControlResponse::json(200, "{}".to_owned())
            })
        }),
    )
    .await
    .unwrap();
    let port = listener.local_addr().port();

    let mut tasks = Vec::new();
    for _ in 0..8 {
        tasks.push(tokio::spawn(async move {
            http_request(port, "GET", wire::CATALOG_PATH, "", "").await
        }));
    }
    for _ in 0..8 {
        entered.acquire().await.unwrap().forget();
    }

    let ninth = http_request(port, "GET", wire::CATALOG_PATH, "", "").await;
    assert_eq!(ninth.status, 503);
    assert_eq!(ninth.error_code(), error_codes::BUSY);

    release.cancel();
    for t in tasks {
        assert_eq!(t.await.unwrap().status, 200);
    }
    listener.stop().await;
}
