#![cfg(feature = "backend")]

mod common;

use std::sync::Arc;

use common::{GatewayHarness, make_command};
use mpt_remote_tool_gateway::{
    HostCancellation,
    connection_code::{self, ControlConnection},
    crypto,
    wire::{self, ControlCommandParameter},
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Verifies exact wire JSON shape compatibility with Android's `MobileToolControlConnectionCode`
/// and `MobileToolControlWire`.
#[tokio::test]
async fn connection_code_and_catalog_match_android_contract() {
    let token = crypto::base64url_encode(&[0x42; 32]);
    let code = connection_code::encode(&ControlConnection {
        version: 1,
        endpoint: "http://100.64.0.2:49541".to_owned(),
        grant_id: "g-android01".to_owned(),
        device_name: "工作电脑".to_owned(),
        token: token.clone(),
    });
    let payload_b64 = code.strip_prefix("mpt://control/").unwrap();
    let payload: Value =
        serde_json::from_slice(&crypto::base64url_decode(payload_b64).unwrap()).unwrap();
    assert_eq!(payload["version"], 1);
    assert_eq!(payload["endpoint"], "http://100.64.0.2:49541");
    assert_eq!(payload["grantId"], "g-android01");
    assert_eq!(payload["deviceName"], "工作电脑");
    assert_eq!(payload["token"], token);

    let harness = GatewayHarness::start(true).await;
    let mut cmd = make_command("input-monitor.pause", "input-monitor", "暂停提醒", "", false, &[], None);
    cmd.parameters.push(ControlCommandParameter {
        id: "minutes".to_owned(),
        label: "分钟数".to_owned(),
        param_type: "integer".to_owned(),
        required: true,
        default_value: "15".to_owned(),
    });
    harness
        .bridge
        .with_tool("input-monitor", "input-monitor", "休息提醒")
        .with_command(cmd);
    let (_, grant_token, _) = harness.grant("Pixel", &["input-monitor.pause"], false).await;

    let cat = harness.get(&grant_token, wire::CATALOG_PATH).await.json();
    assert!(cat["device"]["name"].is_string());
    assert!(cat["device"]["platform"].is_string());

    let tool = &cat["tools"][0];
    for key in ["toolId", "moduleId", "title", "description", "category", "state", "availability"] {
        assert!(tool.get(key).is_some(), "missing tool.{key}");
    }

    let c = &cat["commands"][0];
    for key in [
        "commandId",
        "moduleId",
        "title",
        "subtitle",
        "dangerLevel",
        "requiresElevation",
        "supportsProgress",
        "supportsCancellation",
        "parameters",
        "allowed",
        "notAllowedReason",
    ] {
        assert!(c.get(key).is_some(), "missing command.{key}");
    }
    let param = &c["parameters"][0];
    for key in ["id", "label", "type", "required", "defaultValue"] {
        assert!(param.get(key).is_some(), "missing parameter.{key}");
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn invocation_and_cancel_shapes_match_android_contract() {
    let harness = GatewayHarness::start(true).await;
    harness
        .bridge
        .with_command(make_command("svc.restart", "nssm-manager", "重启服务", "", true, &[], None));
    harness.bridge.set_cancel_handler(Arc::new(|inv| {
        Ok(HostCancellation {
            accepted: true,
            invocation_id: inv,
            state: "cancelling".to_owned(),
            message: "已请求取消".to_owned(),
        })
    }));
    let (_, token, _) = harness.grant("Pixel", &["svc.restart"], true).await;

    // 202 awaiting-confirmation is non-terminal and carries full result block.
    let pending_reply = harness.submit(&token, "android-inv-001", "svc.restart", json!({})).await;
    assert_eq!(pending_reply.status, 202);
    let pending = pending_reply.json();
    for key in ["invocationId", "commandId", "state", "message", "terminal", "result"] {
        assert!(pending.get(key).is_some(), "missing invocation.{key}");
    }
    assert_eq!(pending["state"], "awaiting-confirmation");
    assert_eq!(pending["terminal"], false);
    for rkey in [
        "invocationId",
        "state",
        "summary",
        "logCursor",
        "errorCode",
        "errorMessage",
        "retryable",
        "errorDetails",
    ] {
        assert!(pending["result"].get(rkey).is_some(), "missing result.{rkey}");
    }

    // Claimed -> non-terminal.
    harness
        .service
        .claim_confirmation("android-inv-001", CancellationToken::new())
        .await
        .unwrap();
    let claimed = harness
        .get(&token, "/mpt-control/v1/invocations/android-inv-001")
        .await
        .json();
    assert_eq!(claimed["state"], "claimed");
    assert_eq!(claimed["terminal"], false);

    // Cancel reply includes both accepted & cancelAccepted and keeps invocation shape.
    let cancel = harness
        .post(&token, "/mpt-control/v1/invocations/android-inv-001/cancel", "")
        .await
        .json();
    assert_eq!(cancel["accepted"], true);
    assert_eq!(cancel["cancelAccepted"], true);
    assert_eq!(cancel["state"], "cancelling");
    assert_eq!(cancel["cancelState"], "cancelling");
    assert_eq!(cancel["terminal"], false);
    assert_eq!(cancel["invocationId"], "android-inv-001");
    assert_eq!(cancel["commandId"], "svc.restart");
    assert!(cancel["result"].is_object());

    // Error envelope matches {"error":{"code":"...","message":"..."}}.
    let err = harness.get(&token, "/mpt-control/v1/invocations/does-not-exist").await;
    assert_eq!(err.status, 404);
    let err_json = err.json();
    assert!(err_json["error"]["code"].is_string());
    assert!(err_json["error"]["message"].is_string());
    harness.shutdown().await;
}
