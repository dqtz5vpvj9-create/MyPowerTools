#![cfg(feature = "backend")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{GatewayHarness, make_command, never_ending_no_terminal_exec, wait_for_terminal};
use mpt_remote_tool_gateway::{
    GatewayError, HostCancellation, HostExecutionEvent,
    wire::{self, ControlInvocationResult, error_codes},
};
use serde_json::{Map, json};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn elevated_and_constrained_commands_rejected_without_allow_elevated() {
    let harness = GatewayHarness::start(true).await;
    harness
        .bridge
        .with_command(make_command("svc.restart", "nssm-manager", "重启服务", "", true, &[], None))
        .with_command(make_command(
            "svc.stop",
            "nssm-manager",
            "停止服务",
            "",
            false,
            &["requiresElevatedWrites"],
            None,
        ));
    let (_, token, _) = harness.grant("手机", &["svc.restart", "svc.stop"], false).await;

    let r1 = harness.submit(&token, "inv-elev-000001", "svc.restart", json!({})).await;
    assert_eq!(r1.status, 403);
    assert_eq!(r1.error_code(), error_codes::ELEVATION_NOT_ALLOWED);

    let r2 = harness.submit(&token, "inv-elev-000002", "svc.stop", json!({})).await;
    assert_eq!(r2.status, 403);
    assert_eq!(r2.error_code(), error_codes::ELEVATION_NOT_ALLOWED);

    assert_eq!(harness.bridge.exec_count(), 0);
    assert!(harness.service.invocations.pending_confirmations().is_empty());
    harness.shutdown().await;
}

#[tokio::test]
async fn explicit_approval_kinds_and_unsupported_kind_fail_closed() {
    let harness = GatewayHarness::start(true).await;
    let mut elev_exec = Map::new();
    elev_exec.insert("approval".to_owned(), json!("elevated"));
    let mut desk_exec = Map::new();
    desk_exec.insert("approval".to_owned(), json!("desktop"));
    let mut unsup_exec = Map::new();
    unsup_exec.insert("approval".to_owned(), json!("interactive-uac"));

    harness
        .bridge
        .with_command(make_command("demo.elev", "demo", "提权", "", false, &[], Some(elev_exec)))
        .with_command(make_command("demo.desk", "demo", "确认", "", false, &[], Some(desk_exec)))
        .with_command(make_command("demo.uac", "demo", "UAC", "", false, &[], Some(unsup_exec)));

    let (_, denied_tok, _) = harness.grant("手机 A", &["demo.elev"], false).await;
    let (_, allowed_tok, _) = harness.grant("手机 B", &["demo.elev", "demo.desk", "demo.uac"], true).await;

    let d = harness.submit(&denied_tok, "inv-ap-001", "demo.elev", json!({})).await;
    assert_eq!(d.status, 403);
    assert_eq!(d.error_code(), error_codes::ELEVATION_NOT_ALLOWED);

    let e = harness.submit(&allowed_tok, "inv-ap-002", "demo.elev", json!({})).await;
    assert_eq!(e.status, 202);
    assert_eq!(e.json()["state"], "awaiting-confirmation");

    let k = harness.submit(&allowed_tok, "inv-ap-003", "demo.desk", json!({})).await;
    assert_eq!(k.status, 202);
    assert_eq!(k.json()["state"], "awaiting-confirmation");

    let u = harness.submit(&allowed_tok, "inv-ap-004", "demo.uac", json!({})).await;
    assert_eq!(u.status, 409);
    assert_eq!(u.error_code(), error_codes::UNSUPPORTED_CONFIRMATION);
    assert_eq!(harness.bridge.exec_count(), 0);
    harness.shutdown().await;
}

#[tokio::test]
async fn claim_boundary_rejects_narrowed_whitelist_cleared_elevation_and_revocation() {
    // 1. Narrowed whitelist while catalog read is blocked.
    {
        let harness = GatewayHarness::start(true).await;
        harness.bridge.with_command(make_command("svc.restart", "nssm-manager", "重启", "", true, &[], None));
        let (grant_id, token, _) = harness.grant("手机", &["svc.restart"], true).await;
        assert_eq!(harness.submit(&token, "inv-b-0001", "svc.restart", json!({})).await.status, 202);

        let (entered, release) = harness.bridge.set_catalog_gate();
        let svc = Arc::clone(&harness.service);
        let claim_task = tokio::spawn(async move {
            svc.claim_confirmation("inv-b-0001", CancellationToken::new()).await
        });
        entered.cancelled().await;
        harness
            .service
            .update_grant(&grant_id, "手机", &[], true)
            .await
            .unwrap();
        release.cancel();

        let err = claim_task.await.unwrap().unwrap_err().to_string();
        assert!(err.contains("授权"), "err={err}");
        let rec = harness.service.invocations.find("inv-b-0001").unwrap();
        assert!(rec.snapshot().terminal);
        assert_eq!(rec.to_wire().result.error_code, error_codes::COMMAND_NOT_AUTHORIZED);
        assert_eq!(harness.bridge.exec_count(), 0);
        harness.shutdown().await;
    }

    // 2. Elevation cleared while catalog read is blocked.
    {
        let harness = GatewayHarness::start(true).await;
        harness.bridge.with_command(make_command("svc.restart", "nssm-manager", "重启", "", true, &[], None));
        let (grant_id, token, _) = harness.grant("手机", &["svc.restart"], true).await;
        assert_eq!(harness.submit(&token, "inv-b-0002", "svc.restart", json!({})).await.status, 202);

        let (entered, release) = harness.bridge.set_catalog_gate();
        let svc = Arc::clone(&harness.service);
        let claim_task = tokio::spawn(async move {
            svc.claim_confirmation("inv-b-0002", CancellationToken::new()).await
        });
        entered.cancelled().await;
        let cmds = vec!["svc.restart".to_owned()];
        harness
            .service
            .update_grant(&grant_id, "手机", &cmds, false)
            .await
            .unwrap();
        release.cancel();

        let err = claim_task.await.unwrap().unwrap_err().to_string();
        assert!(err.contains("提权"), "err={err}");
        let rec = harness.service.invocations.find("inv-b-0002").unwrap();
        assert!(rec.snapshot().terminal);
        assert_eq!(rec.to_wire().result.error_code, error_codes::ELEVATION_NOT_ALLOWED);
        assert_eq!(harness.bridge.exec_count(), 0);
        harness.shutdown().await;
    }

    // 3. Grant revoked while catalog read is blocked.
    {
        let harness = GatewayHarness::start(true).await;
        harness.bridge.with_command(make_command("svc.restart", "nssm-manager", "重启", "", true, &[], None));
        let (grant_id, token, _) = harness.grant("手机", &["svc.restart"], true).await;
        assert_eq!(harness.submit(&token, "inv-b-0003", "svc.restart", json!({})).await.status, 202);

        let (entered, release) = harness.bridge.set_catalog_gate();
        let svc = Arc::clone(&harness.service);
        let claim_task = tokio::spawn(async move {
            svc.claim_confirmation("inv-b-0003", CancellationToken::new()).await
        });
        entered.cancelled().await;
        harness
            .service
            .revoke_grant(&grant_id, CancellationToken::new())
            .await
            .unwrap();
        release.cancel();

        let err = claim_task.await.unwrap().unwrap_err().to_string();
        assert!(err.contains("撤销") || err.contains("结束"), "err={err}");
        let rec = harness.service.invocations.find("inv-b-0003").unwrap();
        assert!(rec.snapshot().terminal);
        assert!(!rec.snapshot().claimed);
        assert_eq!(harness.bridge.exec_count(), 0);
        assert_eq!(harness.get(&token, wire::CATALOG_PATH).await.status, 401);
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn concurrent_claims_have_one_winner_and_reject_after_claim_is_refused() {
    let harness = GatewayHarness::start(true).await;
    harness.bridge.with_command(make_command("svc.restart", "nssm-manager", "重启", "", true, &[], None));
    let (_, token, _) = harness.grant("手机", &["svc.restart"], true).await;
    assert_eq!(
        harness
            .submit(&token, "inv-claim-000010", "svc.restart", json!({ "service": "Spooler" }))
            .await
            .status,
        202
    );

    let s1 = Arc::clone(&harness.service);
    let s2 = Arc::clone(&harness.service);
    let (r1, r2) = tokio::join!(
        tokio::spawn(async move { s1.claim_confirmation("inv-claim-000010", CancellationToken::new()).await }),
        tokio::spawn(async move { s2.claim_confirmation("inv-claim-000010", CancellationToken::new()).await }),
    );
    let wins = usize::from(r1.unwrap().is_ok()) + usize::from(r2.unwrap().is_ok());
    assert_eq!(wins, 1);

    // Reject after claim must fail so real runtime outcome wins.
    let rej = harness.service.resolve_confirmation(
        json!({ "invocationId": "inv-claim-000010", "accepted": false })
            .as_object()
            .unwrap(),
    );
    assert!(rej.is_err());

    // Resolve with permission-required stays a real retryable terminal state.
    let resolved = harness
        .service
        .resolve_confirmation(
            json!({
                "invocationId": "inv-claim-000010",
                "accepted": true,
                "state": "permission-required",
                "errorMessage": "Broker approval required.",
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
    assert_eq!(resolved["terminal"], true);
    assert_eq!(resolved["state"], "permission-required");
    assert_eq!(resolved["result"]["errorCode"], "permission-required");
    assert_eq!(resolved["result"]["retryable"], true);
    harness.shutdown().await;
}

#[tokio::test]
async fn resolve_without_claim_refused_and_concurrent_resolves_keep_single_terminal() {
    let harness = GatewayHarness::start(true).await;
    harness.bridge.with_command(make_command("svc.restart", "nssm-manager", "重启", "", true, &[], None));
    let (_, token, _) = harness.grant("手机", &["svc.restart"], true).await;
    assert_eq!(harness.submit(&token, "inv-term-0001", "svc.restart", json!({})).await.status, 202);

    let premature = harness.service.resolve_confirmation(
        json!({ "invocationId": "inv-term-0001", "accepted": true, "state": "succeeded" })
            .as_object()
            .unwrap(),
    );
    assert!(premature.unwrap_err().to_string().contains("claim"));

    harness
        .service
        .claim_confirmation("inv-term-0001", CancellationToken::new())
        .await
        .unwrap();

    let s1 = Arc::clone(&harness.service);
    let s2 = Arc::clone(&harness.service);
    let (a, b) = tokio::join!(
        tokio::task::spawn_blocking(move || {
            s1.resolve_confirmation(
                json!({ "invocationId": "inv-term-0001", "accepted": true, "state": "succeeded", "summary": "成功" })
                    .as_object()
                    .unwrap(),
            )
        }),
        tokio::task::spawn_blocking(move || {
            s2.resolve_confirmation(
                json!({ "invocationId": "inv-term-0001", "accepted": true, "state": "failed", "errorMessage": "失败" })
                    .as_object()
                    .unwrap(),
            )
        }),
    );
    let _ = a.unwrap().unwrap();
    let _ = b.unwrap().unwrap();

    let read = harness.get(&token, "/mpt-control/v1/invocations/inv-term-0001").await.json();
    let winner = read["state"].as_str().unwrap().to_owned();
    assert!(winner == "succeeded" || winner == "failed");
    assert_eq!(read["terminal"], true);

    let flip = if winner == "succeeded" { "failed" } else { "succeeded" };
    let after = harness
        .service
        .resolve_confirmation(
            json!({ "invocationId": "inv-term-0001", "accepted": true, "state": flip })
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(after["state"], winner);
    harness.shutdown().await;
}

#[tokio::test]
async fn phone_cancel_on_pending_vs_claimed_and_unconfirmed_cancel_never_turns_cancelled() {
    let harness = GatewayHarness::start(true).await;
    harness
        .bridge
        .with_command(make_command("svc.restart", "nssm-manager", "重启", "", true, &[], None))
        .with_command(make_command("demo.ends", "demo", "无终态", "", false, &[], None));
    harness.bridge.set_exec_handler(never_ending_no_terminal_exec());
    let (_, token, _) = harness.grant("手机", &["svc.restart", "demo.ends"], true).await;

    // Pending unclaimed cancels locally without calling runtime.
    harness.submit(&token, "inv-pc-0001", "svc.restart", json!({})).await;
    let c1 = harness
        .post(&token, "/mpt-control/v1/invocations/inv-pc-0001/cancel", "")
        .await
        .json();
    assert_eq!(c1["accepted"], true);
    assert_eq!(c1["terminal"], true);
    assert_eq!(c1["state"], "cancelled");
    assert!(harness.bridge.cancellations().is_empty());

    // Claimed with rejected runtime cancel keeps state=claimed and reports cancelState.
    harness.bridge.set_cancel_handler(Arc::new(|inv| {
        Ok(HostCancellation {
            accepted: false,
            invocation_id: inv,
            state: "not-found".to_owned(),
            message: "运行时还没有这个调用。".to_owned(),
        })
    }));
    harness.submit(&token, "inv-pc-0002", "svc.restart", json!({})).await;
    harness
        .service
        .claim_confirmation("inv-pc-0002", CancellationToken::new())
        .await
        .unwrap();
    let c2 = harness
        .post(&token, "/mpt-control/v1/invocations/inv-pc-0002/cancel", "")
        .await
        .json();
    assert_eq!(c2["accepted"], false);
    assert_eq!(c2["state"], "claimed");
    assert_eq!(c2["cancelState"], "not-found");
    assert_eq!(c2["terminal"], false);

    // Accepted cancel that never gets a terminal event becomes failed + cancel-unconfirmed.
    harness.bridge.set_cancel_handler(Arc::new(|inv| {
        Ok(HostCancellation {
            accepted: true,
            invocation_id: inv,
            state: "cancelling".to_owned(),
            message: "运行时已接受取消。".to_owned(),
        })
    }));
    harness.submit(&token, "inv-pc-0003", "demo.ends", json!({})).await;
    let c3 = harness
        .post(&token, "/mpt-control/v1/invocations/inv-pc-0003/cancel", "")
        .await
        .json();
    assert_eq!(c3["accepted"], true);
    assert_eq!(c3["state"], "cancelling");
    assert_eq!(c3["terminal"], false);

    let final3 = wait_for_terminal(&harness, &token, "inv-pc-0003", Duration::from_secs(7)).await;
    assert_eq!(final3["state"], "failed");
    assert_eq!(final3["result"]["errorCode"], error_codes::CANCEL_UNCONFIRMED);
    assert_eq!(final3["result"]["retryable"], true);
    harness.shutdown().await;
}

#[tokio::test]
async fn other_devices_submit_while_revocation_waits_on_slow_cancel_and_failing_cancel_still_revokes() {
    let harness = GatewayHarness::start(true).await;
    harness
        .bridge
        .with_command(make_command("demo.long", "demo", "长", "", false, &[], None))
        .with_command(make_command("demo.status", "demo", "短", "", false, &[], None));
    harness.bridge.set_exec_handler(Arc::new(|inv, cmd, _, events, cancel| {
        Box::pin(async move {
            if cmd == "demo.long" {
                events.emit(HostExecutionEvent {
                    invocation_id: inv,
                    command_id: cmd,
                    state: "running".to_owned(),
                    message: "运行中".to_owned(),
                    terminal: false,
                    final_response: None,
                });
                cancel.cancelled().await;
            } else {
                events.emit(HostExecutionEvent {
                    invocation_id: inv.clone(),
                    command_id: cmd,
                    state: "succeeded".to_owned(),
                    message: "完成".to_owned(),
                    terminal: true,
                    final_response: Some(ControlInvocationResult {
                        invocation_id: inv,
                        state: "succeeded".to_owned(),
                        summary: "完成".to_owned(),
                        log_cursor: String::new(),
                        error_code: String::new(),
                        error_message: String::new(),
                        retryable: false,
                        error_details: None,
                    }),
                });
            }
            Ok(())
        })
    }));
    let (slow_grant, slow_tok, _) = harness.grant("手机 A", &["demo.long"], false).await;
    let (_, fast_tok, _) = harness.grant("手机 B", &["demo.status"], false).await;

    harness.submit(&slow_tok, "inv-slow-0001", "demo.long", json!({})).await;
    let (entered, release) = harness.bridge.set_cancel_gate();
    let svc = Arc::clone(&harness.service);
    let rev_id = slow_grant.clone();
    let revoke_task = tokio::spawn(async move {
        svc.revoke_grant(&rev_id, CancellationToken::new()).await
    });
    entered.cancelled().await;

    // Device A token is already dead while cancel is blocked; Device B still succeeds.
    assert_eq!(harness.get(&slow_tok, wire::CATALOG_PATH).await.status, 401);
    let fast = harness.submit(&fast_tok, "inv-fast-0001", "demo.status", json!({})).await;
    assert_eq!(fast.status, 200);
    assert_eq!(fast.json()["state"], "succeeded");

    release.cancel();
    revoke_task.await.unwrap().unwrap();
    harness.bridge.clear_cancel_gate();
    assert!(harness.service.grants.find(&slow_grant).is_none());

    // Failing cancel still revokes.
    let (g2, tok2, _) = harness.grant("手机 C", &["demo.long"], false).await;
    harness.bridge.set_cancel_handler(Arc::new(|_| {
        Err(GatewayError::host_unavailable("runtime gone"))
    }));
    harness.submit(&tok2, "inv-slow-0002", "demo.long", json!({})).await;
    let r = harness
        .service
        .revoke_grant(&g2, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(r["cancelledInvocations"], 0);
    assert!(harness.service.grants.find(&g2).is_none());
    assert_eq!(harness.get(&tok2, wire::CATALOG_PATH).await.status, 401);
    harness.shutdown().await;
}

#[tokio::test]
async fn revoke_during_blocked_catalog_read_rejects_in_flight_submission() {
    let harness = GatewayHarness::start(true).await;
    harness.bridge.with_command(make_command("demo.status", "demo", "状态", "", false, &[], None));
    let (grant_id, token, _) = harness.grant("手机", &["demo.status"], false).await;
    let (entered, release) = harness.bridge.set_catalog_gate();

    let port = harness.port().await;
    let tok_clone = token.clone();
    let sub_task = tokio::spawn(async move {
        let body = json!({
            "invocationId": "inv-race-0001",
            "commandId": "demo.status",
            "args": {},
        })
        .to_string();
        common::http_request(port, "POST", wire::INVOCATIONS_PATH, &tok_clone, &body).await
    });

    entered.cancelled().await;
    harness
        .service
        .revoke_grant(&grant_id, CancellationToken::new())
        .await
        .unwrap();
    release.cancel();

    let reply = sub_task.await.unwrap();
    assert_eq!(reply.status, 401);
    assert_eq!(reply.error_code(), error_codes::UNAUTHORIZED);
    assert_eq!(harness.bridge.exec_count(), 0);
    assert!(harness.service.invocations.find("inv-race-0001").is_none());
    harness.shutdown().await;
}

#[tokio::test]
async fn grant_update_works_while_listener_stopped_and_has_no_code_or_endpoint() {
    let harness = GatewayHarness::start(true).await;
    harness.bridge.with_command(make_command("svc.restart", "nssm-manager", "重启", "", true, &[], None));
    let (grant_id, _, _) = harness.grant("手机", &["svc.restart"], true).await;
    harness.service.stop_listener().await;

    let cmds = vec!["svc.restart".to_owned()];
    let updated = harness
        .service
        .update_grant(&grant_id, "手机", &cmds, false)
        .await
        .unwrap();
    assert_eq!(updated["endpoint"], "");
    assert_eq!(updated["allowElevated"], false);
    assert!(updated.get("code").is_none());
    harness.shutdown().await;
}
