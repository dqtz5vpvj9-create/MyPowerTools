#![cfg(feature = "backend")]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::TempDir;
use mpt_remote_tool_gateway::{
    CoreDispatchRequest, CoreDispatchResponse, GatewayHandle, HostCancellation, HostCatalog,
    HostCommandDescriptor, HostExecutionEvent, InMemorySecretStore,
    module::normalize_root,
    wire::{ControlInvocationResult, commands},
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn default_dispatcher_fails_closed() {
    let temp = TempDir::new("fail-closed");
    let inspect = mpt_remote_tool_gateway::execute(
        temp.path(),
        commands::INSPECT,
        json!({ "includeCatalog": true }),
    )
    .await
    .unwrap();
    assert_eq!(inspect["listener"]["running"], false);
    assert_eq!(inspect["listener"]["enabled"], false);
    assert_eq!(inspect["hostReachable"], false);
    assert!(inspect.get("catalogError").is_some());
    assert!(inspect.get("catalog").is_none());
    mpt_remote_tool_gateway::shutdown(temp.path()).await;
}

#[tokio::test]
async fn execute_rejects_unknown_command_and_non_object_args() {
    let temp = TempDir::new("unknown-cmd");
    let err = mpt_remote_tool_gateway::execute(temp.path(), "remote-tool-gateway.nope", json!({}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("未知"));

    let bad_args = mpt_remote_tool_gateway::execute(temp.path(), commands::INSPECT, json!(["x"]))
        .await
        .unwrap_err();
    assert!(bad_args.to_string().contains("JSON 对象"));
    mpt_remote_tool_gateway::shutdown(temp.path()).await;
}

#[tokio::test]
async fn execute_covers_full_command_lifecycle_with_typed_callback_and_local_secrets() {
    let temp = TempDir::new("module-life");
    let handle = GatewayHandle::new(temp.path().to_path_buf(), true);
    let callback = Arc::new(|req: CoreDispatchRequest, _cancel: CancellationToken| {
        Box::pin(async move {
            match req {
                CoreDispatchRequest::GetCatalog => Ok(CoreDispatchResponse::Catalog(HostCatalog {
                    tools: Vec::new(),
                    commands: vec![HostCommandDescriptor {
                        command_id: "demo.status".to_owned(),
                        module_id: "demo".to_owned(),
                        title: "状态".to_owned(),
                        subtitle: "demo".to_owned(),
                        danger_level: String::new(),
                        requires_elevation: false,
                        supports_progress: false,
                        supports_cancellation: true,
                        parameters: Vec::new(),
                        constraints: Vec::new(),
                        execution: None,
                    }],
                })),
                CoreDispatchRequest::Execute {
                    invocation_id,
                    command_id,
                    ..
                } => Ok(CoreDispatchResponse::Execution(vec![HostExecutionEvent {
                    invocation_id: invocation_id.clone(),
                    command_id,
                    state: "succeeded".to_owned(),
                    message: "ok".to_owned(),
                    terminal: true,
                    final_response: Some(ControlInvocationResult {
                        invocation_id,
                        state: "succeeded".to_owned(),
                        summary: "ok".to_owned(),
                        log_cursor: String::new(),
                        error_code: String::new(),
                        error_message: String::new(),
                        retryable: false,
                        error_details: None,
                    }),
                }])),
                CoreDispatchRequest::Cancel { invocation_id } => {
                    Ok(CoreDispatchResponse::Cancellation(HostCancellation {
                        accepted: false,
                        invocation_id,
                        state: "not-found".to_owned(),
                        message: "none".to_owned(),
                    }))
                }
                CoreDispatchRequest::Ping => Ok(CoreDispatchResponse::Ping(true)),
            }
        }) as mpt_remote_tool_gateway::BoxFuture<
            'static,
            Result<CoreDispatchResponse, mpt_remote_tool_gateway::GatewayError>,
        >
    });
    handle
        .set_secret_store(Arc::new(InMemorySecretStore::new()))
        .await;
    handle
        .set_dispatcher(Arc::new(mpt_remote_tool_gateway::CallbackDispatcher::new(
            callback,
        )))
        .await;

    // Creating a grant before starting listener must fail.
    let no_listener = handle
        .execute_command(commands::GRANT_CREATE, json!({ "deviceName": "手机" }))
        .await;
    assert!(no_listener.is_err());

    let started = handle
        .execute_command(
            commands::LISTENER_START,
            json!({ "address": "127.0.0.1", "port": 0 }),
        )
        .await
        .unwrap();
    assert_eq!(started["running"], true);

    let created = handle
        .execute_command(
            commands::GRANT_CREATE,
            json!({ "deviceName": "我的手机", "commandIds": "demo.status", "allowElevated": false }),
        )
        .await
        .unwrap();
    let grant_id = created["grantId"].as_str().unwrap().to_owned();
    let code = created["code"].as_str().unwrap().to_owned();
    assert!(code.starts_with("mpt://control/"));

    // Token lives in secrets/, never in grants.json, preferences.json, or inspect.
    let grants_text = tokio::fs::read_to_string(temp.path().join("grants.json")).await.unwrap();
    let prefs_text = tokio::fs::read_to_string(temp.path().join("preferences.json")).await.unwrap();
    let inspect = handle
        .execute_command(commands::INSPECT, json!({ "includeCatalog": true }))
        .await
        .unwrap();
    assert_eq!(inspect["hostReachable"], true);
    assert_eq!(inspect["grants"].as_array().unwrap().len(), 1);
    let token = handle.service().await.grants.read_token(&grant_id).await.unwrap().unwrap();
    assert!(!grants_text.contains(&token));
    assert!(!prefs_text.contains(&token));
    assert!(!inspect.to_string().contains(&token));

    // Grant code command returns fresh code.
    let recode = handle
        .execute_command(commands::GRANT_CODE, json!({ "grantId": grant_id }))
        .await
        .unwrap();
    assert_eq!(recode["code"], code);

    // Revoke deletes grant and secret.
    let revoked = handle
        .execute_command(commands::GRANT_REVOKE, json!({ "grantId": grant_id }))
        .await
        .unwrap();
    assert_eq!(revoked["revoked"], grant_id);
    assert!(handle.execute_command(commands::GRANT_CODE, json!({ "grantId": grant_id })).await.is_err());

    let stopped = handle.execute_command(commands::LISTENER_STOP, json!({})).await.unwrap();
    assert_eq!(stopped["running"], false);
    handle.service().await.shutdown().await;
}

#[tokio::test]
async fn corrupt_preferences_and_grants_fail_closed_without_overwriting() {
    let temp_prefs = TempDir::new("corrupt-prefs");
    let prefs_path = temp_prefs.path().join("preferences.json");
    tokio::fs::write(&prefs_path, "{broken").await.unwrap();
    let err = mpt_remote_tool_gateway::execute(temp_prefs.path(), commands::INSPECT, json!({}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("设置文件已损坏"));
    assert_eq!(tokio::fs::read_to_string(&prefs_path).await.unwrap(), "{broken");
    mpt_remote_tool_gateway::shutdown(temp_prefs.path()).await;

    let temp_grants = TempDir::new("corrupt-grants");
    let grants_path = temp_grants.path().join("grants.json");
    tokio::fs::write(&grants_path, "[1,2,3]").await.unwrap();
    let err = mpt_remote_tool_gateway::execute(temp_grants.path(), commands::INSPECT, json!({}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("授权文件已损坏"));
    assert_eq!(tokio::fs::read_to_string(&grants_path).await.unwrap(), "[1,2,3]");
    mpt_remote_tool_gateway::shutdown(temp_grants.path()).await;
}

#[tokio::test]
async fn settings_reject_non_tailnet_reserved_port_and_unknown_keys() {
    let temp = TempDir::new("settings-val");
    let handle = GatewayHandle::new(temp.path().to_path_buf(), false);
    assert!(handle.validate_settings(json!({ "listenAddress": "192.168.1.20" }).as_object().unwrap()).is_err());
    assert!(handle.validate_settings(json!({ "listenAddress": "0.0.0.0" }).as_object().unwrap()).is_err());
    assert!(handle.validate_settings(json!({ "port": 47165 }).as_object().unwrap()).is_err());
    assert!(handle.validate_settings(json!({ "allowLoopback": true }).as_object().unwrap()).is_err());
    assert!(
        handle
            .validate_settings(
                json!({ "listenAddress": "100.64.0.2", "port": 49541, "listenerEnabled": false })
                    .as_object()
                    .unwrap()
            )
            .is_ok()
    );
}

#[tokio::test]
async fn run_blocks_idly_when_disabled_and_exits_cleanly_on_cancel() {
    let temp = TempDir::new("run-cancel");
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    let root = temp.path().to_path_buf();
    let task = tokio::spawn(async move {
        mpt_remote_tool_gateway::run(root, "remote-tool-gateway.service".to_owned(), cancel_bg).await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!task.is_finished());
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("run must exit on cancel")
        .unwrap()
        .unwrap();
    mpt_remote_tool_gateway::shutdown(temp.path()).await;
}

#[tokio::test]
async fn data_roots_are_isolated_from_each_other() {
    let root_a = TempDir::new("iso-a");
    let root_b = TempDir::new("iso-b");
    let handle_a = mpt_remote_tool_gateway::shared_handle(root_a.path());
    let handle_b = mpt_remote_tool_gateway::shared_handle(root_b.path());
    assert!(!Arc::ptr_eq(&handle_a, &handle_b));
    let same_a = mpt_remote_tool_gateway::shared_handle(root_a.path());
    assert!(Arc::ptr_eq(&handle_a, &same_a));
    mpt_remote_tool_gateway::shutdown(root_a.path()).await;
    mpt_remote_tool_gateway::shutdown(root_b.path()).await;
}

#[tokio::test]
async fn default_secret_store_persists_grants_locally_when_standalone() {
    let temp = TempDir::new("vault-standalone");
    let handle = GatewayHandle::new(temp.path().to_path_buf(), true);
    handle
        .execute_command(
            commands::LISTENER_START,
            json!({ "address": "127.0.0.1", "port": 0 }),
        )
        .await
        .unwrap();
    let created = handle
        .execute_command(
            commands::GRANT_CREATE,
            json!({ "deviceName": "我的手机", "commandIds": ["demo.status"] }),
        )
        .await
        .unwrap();
    let grant_id = created["grantId"].as_str().unwrap().to_owned();
    assert!(temp.path().join("secrets").exists());
    assert!(
        handle
            .service()
            .await
            .grants
            .read_token(&grant_id)
            .await
            .unwrap()
            .is_some()
    );
    handle.service().await.shutdown().await;
}

#[test]
fn normalize_root_matches_before_and_after_directory_creation() {
    let temp = TempDir::new("norm-root");
    let nested_slash = temp.path().join("state/tools/remote-tool-gateway");
    let nested_native = temp
        .path()
        .join("state")
        .join("tools")
        .join("remote-tool-gateway");
    let before_slash = normalize_root(&nested_slash);
    let before_native = normalize_root(&nested_native);
    assert_eq!(before_slash, before_native);

    std::fs::create_dir_all(&nested_native).unwrap();
    let after = normalize_root(&nested_slash);
    assert_eq!(before_slash, after);
}

#[tokio::test]
async fn run_service_restart_rebuilds_service_and_preserves_callbacks_and_listeners() {
    let temp = TempDir::new("run-restart");
    let handle = GatewayHandle::new(temp.path().to_path_buf(), true);
    handle
        .set_secret_store(Arc::new(InMemorySecretStore::new()))
        .await;
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_cb = Arc::clone(&seen);
    handle
        .set_change_listener(
            "test-core",
            Arc::new(move |kind, _| {
                seen_cb.lock().unwrap().push(kind.to_owned());
            }),
        )
        .await;
    // Replacing the same key must deduplicate instead of firing twice.
    let seen_cb2 = Arc::clone(&seen);
    handle
        .set_change_listener(
            "test-core",
            Arc::new(move |kind, _| {
                seen_cb2.lock().unwrap().push(kind.to_owned());
            }),
        )
        .await;

    let cancel1 = CancellationToken::new();
    let c1 = cancel1.clone();
    let h1 = &handle;
    let first_task = async {
        h1.run_service("remote-tool-gateway.service".to_owned(), c1)
            .await
    };
    let (res1, ()) = tokio::join!(first_task, async {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel1.cancel();
    });
    res1.unwrap();
    assert!(handle.service().await.is_shutdown());

    // Starting the listener after shutdown must rebuild a live service and keep the listener.
    let started = handle
        .execute_command(
            commands::LISTENER_START,
            json!({ "address": "127.0.0.1", "port": 0 }),
        )
        .await
        .unwrap();
    assert_eq!(started["running"], true);
    assert!(!handle.service().await.is_shutdown());
    let events = seen.lock().unwrap().clone();
    assert_eq!(
        events.iter().filter(|k| k.as_str() == "listener.changed").count(),
        1
    );
    handle.service().await.shutdown().await;
}

#[tokio::test]
async fn shutdown_resets_dispatcher_and_clears_change_listeners() {
    let temp = TempDir::new("shutdown-reset");
    let handle = mpt_remote_tool_gateway::shared_handle(temp.path());
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let events_cb = Arc::clone(&events);
    handle
        .set_change_listener(
            "mpt-core",
            Arc::new(move |kind, _| {
                events_cb.lock().unwrap().push(kind.to_owned());
            }),
        )
        .await;
    handle
        .set_dispatcher(Arc::new(mpt_remote_tool_gateway::CallbackDispatcher::new(
            Arc::new(|req, _| {
                Box::pin(async move {
                    match req {
                        CoreDispatchRequest::Ping => Ok(CoreDispatchResponse::Ping(true)),
                        _ => Err(mpt_remote_tool_gateway::GatewayError::host_unavailable("n/a")),
                    }
                })
            }),
        )))
        .await;
    assert!(handle.service().await.ping_host(CancellationToken::new()).await);

    mpt_remote_tool_gateway::shutdown(temp.path()).await;
    assert!(!handle.service().await.ping_host(CancellationToken::new()).await);
    assert!(events.lock().unwrap().is_empty());
}
