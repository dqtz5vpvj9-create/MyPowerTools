#![cfg(feature = "backend")]

use mpt_doubao_agent::constants::CONTROLLER_UNIT_ID;
use mpt_doubao_agent::ipc::{
    handle_controller_request, handle_stream_session_with_policy, read_framed_json,
    write_framed_json,
};
use mpt_doubao_agent::models::{
    CancelOnDisconnectPolicy, OperationResult, OwnedProcessState, RuntimeSecurityState,
    TcpListenerState,
};
use mpt_doubao_agent::platform::{RuntimeController, build_process_specifications};
use mpt_doubao_agent::service::{
    Endpoints, ServiceEnv, StreamOutcome, create_loopback_client, execute_with_env,
    execute_with_env_cancelable, process_sse_line_with_flag, read_sse_stream,
    tool_action_succeeded,
};
use mpt_doubao_agent::settings::ResolvedPaths;
use mpt_doubao_agent::state::shared_state;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mpt-doubao-agent-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct FakeController {
    state: Mutex<RuntimeSecurityState>,
    starts: AtomicUsize,
    stops: AtomicUsize,
}

impl FakeController {
    fn safe(owned: bool) -> Arc<Self> {
        let owned_processes = if owned {
            vec![OwnedProcessState {
                id: "planner".to_string(),
                process_id: std::process::id(),
                port: 38189,
                started_at_utc: chrono::Utc::now().to_rfc3339(),
                is_validated: true,
                detail: "fixture".to_string(),
            }]
        } else {
            Vec::new()
        };
        let listeners = if owned {
            vec![TcpListenerState::new("127.0.0.1", 38189, std::process::id())]
        } else {
            Vec::new()
        };
        Arc::new(Self {
            state: Mutex::new(RuntimeSecurityState {
                inspection_available: true,
                is_safe: true,
                has_owned_processes: owned,
                listeners,
                detail: "fixture safe".to_string(),
                owned_processes,
            }),
            starts: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
        })
    }
}

impl RuntimeController for FakeController {
    fn inspect(&self, _paths: &ResolvedPaths) -> RuntimeSecurityState {
        self.state.lock().unwrap().clone()
    }

    fn start(&self, _paths: &ResolvedPaths, _cancel: &CancellationToken) -> OperationResult {
        self.starts.fetch_add(1, Ordering::SeqCst);
        OperationResult::ok("started", "fixture")
    }

    fn stop(&self, _paths: &ResolvedPaths, _cancel: &CancellationToken) -> OperationResult {
        self.stops.fetch_add(1, Ordering::SeqCst);
        OperationResult::ok("stopped", "fixture")
    }
}

async fn spawn_fixture_http_server() -> (u16, Arc<Mutex<Vec<String>>>, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = Arc::clone(&seen);
    let cancel = CancellationToken::new();
    let cancel_c = cancel.clone();

    tokio::spawn(async move {
        loop {
            let accept = tokio::select! {
                _ = cancel_c.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((mut stream, _)) = accept else { break };
            let seen_req = Arc::clone(&seen_c);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first_line = raw.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                seen_req.lock().unwrap().push(raw.clone());

                let (status, content_type, body) = if path == "/health" {
                    ("200 OK", "application/json", r#"{"status":"ok"}"#.to_string())
                } else if path == "/config" {
                    ("200 OK", "application/json", "{}".to_string())
                } else if path == "/models" || path == "/api/v3/models" {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"models":[{"name":"doubao-seed-2-0-lite-260428","display_name":"Runtime Seed 2.0"}]}"#
                            .to_string(),
                    )
                } else if path == "/sse" {
                    (
                        "200 OK",
                        "text/event-stream",
                        "event: endpoint\ndata: /messages/?session_id=fixture\n\n".to_string(),
                    )
                } else if path.contains("Action=OverlayStatus") {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"Result":{"running":true,"ready":true,"visible":false,"affinity_ok":true,"affinity_mode":"exclude_from_capture"}}"#
                            .to_string(),
                    )
                } else if path.contains("Action=ShowOverlay") {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"Result":{"ok":true,"running":true,"ready":true,"visible":true}}"#
                            .to_string(),
                    )
                } else if path.contains("Action=HideOverlay")
                    || path.contains("Action=OverlaySelfTest")
                {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"Result":{"ok":true,"running":true,"ready":true,"visible":false}}"#
                            .to_string(),
                    )
                } else if path == "/run/task" {
                    (
                        "200 OK",
                        "text/event-stream",
                        concat!(
                            "data: {\"event\":\"agent_step\",\"action\":\"点击(120, 80)\",\"summary\":\"打开页面\",\"parsed_action\":\"click\"}\n\n",
                            "data: {\"event\":\"screenshot\",\"screen\":{\"width\":1920,\"height\":1080},\"screenshot\":\"iVBORw0KGgo=\"}\n\n",
                            "data: [DONE]\n\n"
                        )
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", "application/json", "{}".to_string())
                };

                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    (port, seen, cancel)
}

fn make_env(dir: &TempDir, port: u16, controller: Arc<dyn RuntimeController>) -> ServiceEnv {
    let base = format!("http://127.0.0.1:{port}");
    ServiceEnv {
        state: shared_state(dir.path()),
        http: create_loopback_client(Duration::from_secs(2)).unwrap(),
        endpoints: Endpoints {
            planner_base_url: base.clone(),
            tool_base_url: base.clone(),
            mcp_base_url: base,
            mcp_host: "127.0.0.1".to_string(),
            mcp_port: port,
            tool_port: port,
        },
        controller,
    }
}

#[tokio::test]
async fn snapshot_local_performs_no_network_and_defaults_auto_start_off() {
    let dir = TempDir::new("local-snap");
    let env = make_env(&dir, 1, FakeController::safe(false));
    let snap = execute_with_env(&env, "doubao-agent.snapshot.local", json!({}))
        .await
        .unwrap();
    assert_eq!(snap["moduleId"], "doubao-agent");
    assert_eq!(snap["session"]["autoStartEnabled"], false);
    assert_eq!(snap["runtimeInstalled"], false);
    assert_eq!(snap["secretConfigured"], false);
}

#[tokio::test]
async fn refresh_overlay_task_and_config_flows_work_against_local_fixture() {
    let dir = TempDir::new("full-flow");
    let (port, seen, cancel) = spawn_fixture_http_server().await;
    let controller = FakeController::safe(false);
    let env = make_env(&dir, port, controller);

    // Save secrets atomically and verify zero leakage.
    let saved = execute_with_env(
        &env,
        "doubao-agent.config.save",
        json!({
            "arkApiKey": "ark-private-123",
            "authKey": "shared-local-auth",
            "authApiKey": "shared-local-auth",
            "plannerApiBaseUrl": format!("http://127.0.0.1:{port}/api/v3"),
            "restartIfOwned": false,
        }),
    )
    .await
    .unwrap();
    let serialized = saved.to_string();
    assert_eq!(saved["operation"]["success"], true);
    assert!(!serialized.contains("ark-private-123"));
    assert!(!serialized.contains("shared-local-auth"));
    assert_eq!(saved["configuration"]["arkApiKeyConfigured"], true);
    assert_eq!(saved["configuration"]["authKeyConfigured"], true);
    assert_eq!(saved["configuration"]["authApiKeyConfigured"], true);

    // Refresh reads services, merged models, and overlay diagnostics.
    let refreshed = execute_with_env(&env, "doubao-agent.refresh", json!({}))
        .await
        .unwrap();
    assert_eq!(refreshed["allServicesOnline"], true);
    assert_eq!(refreshed["overlay"]["exclusionMethod"], "exclude_from_capture");
    assert_eq!(refreshed["models"].as_array().unwrap().len(), 4);

    // Config test checks Tool/Planner/MCP SSE/Model API with auth headers.
    let tested = execute_with_env(&env, "doubao-agent.config.test", json!({}))
        .await
        .unwrap();
    assert_eq!(tested["operation"]["success"], true);
    assert!(!tested.to_string().contains("ark-private-123"));
    let req_dump = seen.lock().unwrap().join("\n");
    assert!(req_dump.contains("X-API-Key: shared-local-auth") || req_dump.contains("x-api-key: shared-local-auth"));
    assert!(req_dump.contains("Bearer ark-private-123") || req_dump.contains("bearer ark-private-123"));

    // Overlay clamps parameters and validates response semantics.
    let overlay = execute_with_env(
        &env,
        "doubao-agent.overlay.action",
        json!({
            "command": "show",
            "x": -10,
            "y": -5,
            "durationMs": 50,
            "radius": 2,
            "userApproved": true
        }),
    )
    .await
    .unwrap();
    assert_eq!(overlay["operation"]["success"], true);
    let overlay_reqs = seen.lock().unwrap().join("\n");
    assert!(overlay_reqs.contains("PositionX=0"));
    assert!(overlay_reqs.contains("PositionY=0"));
    assert!(overlay_reqs.contains("DurationMs=200"));
    assert!(overlay_reqs.contains("Radius=8"));

    // Task run parses SSE events, strips screenshot payload from rawJson, and keeps report.
    let run_res = execute_with_env(
        &env,
        "doubao-agent.task.run",
        json!({
            "instruction": "打开示例页面",
            "modelName": "doubao-seed-2-0-lite-260428",
            "userApproved": true
        }),
    )
    .await
    .unwrap();
    assert_eq!(run_res["operation"]["success"], true);
    assert_eq!(run_res["screenshotCount"], 1);
    assert_eq!(run_res["actionCount"], 1);
    assert_eq!(run_res["lastTaskStatus"], "Complete");
    let trace_str = run_res["trace"].to_string();
    assert!(trace_str.contains("screenshot_metadata"));
    assert!(!trace_str.contains("\"screenshot\":\"iVBORw0KGgo=\""));

    let report = execute_with_env(&env, "doubao-agent.report.get", json!({}))
        .await
        .unwrap();
    assert_eq!(report["status"], "Complete");
    let text = report["text"].as_str().unwrap();
    assert!(text.contains("打开示例页面"));
    assert!(text.contains("doubao-seed-2-0-lite-260428"));
    assert!(!text.contains("data:image"));

    // Self-test and traversal-safe log tail.
    let self_test = execute_with_env(&env, "doubao-agent.self-test", json!({}))
        .await
        .unwrap();
    assert_eq!(self_test["settingsSchema"], "available");
    assert!(self_test["redaction"].as_str().unwrap().contains("****"));

    let err = execute_with_env(
        &env,
        "doubao-agent.logs.tail",
        json!({"file": "../secrets/doubao-computer-use.env"}),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("无效的日志文件名"));

    let tail = execute_with_env(&env, "doubao-agent.logs.tail", json!({"lines": 10}))
        .await
        .unwrap();
    assert!(tail["content"].as_str().unwrap().contains("self-test completed"));

    cancel.cancel();
}

#[tokio::test]
async fn config_save_rejects_mismatched_auth_keys_before_writing() {
    let dir = TempDir::new("auth-mismatch");
    let env = make_env(&dir, 1, FakeController::safe(false));
    let res = execute_with_env(
        &env,
        "doubao-agent.config.save",
        json!({
            "authKey": "tool-secret",
            "authApiKey": "different-mcp-secret",
            "plannerApiBaseUrl": "https://ark.example.test/api/v3",
        }),
    )
    .await
    .unwrap();
    assert_eq!(res["operation"]["success"], false);
    assert_eq!(res["operation"]["technicalDetails"], "auth-keys-mismatch");
    assert!(!env.state.paths.secret_file.exists());
    assert!(!res.to_string().contains("tool-secret"));
    assert!(!res.to_string().contains("different-mcp-secret"));
}

#[test]
fn process_specs_bind_loopback_and_isolate_secrets() {
    let dir = TempDir::new("specs");
    let paths = ResolvedPaths::from_root(dir.path());
    std::fs::create_dir_all(paths.secret_file.parent().unwrap()).unwrap();
    std::fs::write(
        &paths.secret_file,
        "ARK_API_KEY=ark-only\nAUTH_KEY=tool-only\n",
    )
    .unwrap();

    let specs = build_process_specifications(&paths);
    assert_eq!(specs.len(), 3);
    assert!(specs[0].arguments.contains(&"127.0.0.1".to_string()));
    assert!(specs[0].arguments.contains(&"38102".to_string()));
    assert_eq!(specs[0].environment.get("AUTH_KEY").map(String::as_str), Some("tool-only"));
    assert!(!specs[0].environment.contains_key("ARK_API_KEY"));

    assert_eq!(specs[1].environment.get("FASTMCP_HOST").map(String::as_str), Some("127.0.0.1"));
    assert_eq!(specs[1].environment.get("AUTH_API_KEY").map(String::as_str), Some("tool-only"));
    assert!(!specs[1].environment.contains_key("ARK_API_KEY"));

    assert!(specs[2].arguments.contains(&"127.0.0.1".to_string()));
    assert!(specs[2].arguments.contains(&"38189".to_string()));
    assert_eq!(specs[2].environment.get("ARK_API_KEY").map(String::as_str), Some("ark-only"));
    assert!(!specs[2].environment.contains_key("AUTH_KEY"));
    for spec in specs {
        let joined = spec.arguments.join(" ");
        assert!(!joined.contains("ark-only"));
        assert!(!joined.contains("tool-only"));
    }
}

#[test]
fn overlay_semantics_and_sse_terminal_marker() {
    assert!(tool_action_succeeded(
        "ShowOverlay",
        r#"{"Result":{"ok":true,"running":false,"ready":false,"visible":false}}"#
    )
    .is_err());
    assert!(tool_action_succeeded(
        "ShowOverlay",
        r#"{"Result":{"ok":true,"running":true,"ready":true,"visible":true}}"#
    )
    .is_ok());

    let mut data_lines = Vec::new();
    let mut events = Vec::new();
    let (done1, emitted1) =
        process_sse_line_with_flag(": ping", &mut data_lines, &mut |e| events.push(e));
    assert!(!done1 && !emitted1);
    let (done2, _) =
        process_sse_line_with_flag("data: [DONE]", &mut data_lines, &mut |e| events.push(e));
    assert!(!done2);
    let (done3, emitted3) =
        process_sse_line_with_flag("", &mut data_lines, &mut |e| events.push(e));
    assert!(done3 && emitted3);
    assert!(events.is_empty());
}

#[tokio::test]
async fn ipc_framed_json_roundtrip_and_controller_dispatch() {
    let dir = TempDir::new("ipc");
    let state = shared_state(dir.path());
    let controller = FakeController::safe(false);
    let cancel = CancellationToken::new();

    let (mut client, mut server) = tokio::io::duplex(4096);
    write_framed_json(&mut client, &json!({"command": "ping"}))
        .await
        .unwrap();
    let req = read_framed_json(&mut server).await.unwrap().unwrap();
    let resp = handle_controller_request(&req, &state, controller.as_ref(), &cancel).await;
    write_framed_json(&mut server, &resp).await.unwrap();
    let out: Value = read_framed_json(&mut client).await.unwrap().unwrap();
    assert_eq!(out["ok"], true);
    assert_eq!(out["data"]["pong"], true);

    let unknown =
        handle_controller_request(&json!({"command": "bogus"}), &state, controller.as_ref(), &cancel)
            .await;
    assert_eq!(unknown["ok"], false);
}

#[tokio::test]
async fn run_rejects_wrong_unit_id() {
    let dir = TempDir::new("wrong-unit");
    let err = mpt_doubao_agent::run(
        dir.path().to_path_buf(),
        "other.service".to_string(),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains(CONTROLLER_UNIT_ID));
}

#[tokio::test]
async fn mutating_commands_require_explicit_user_approval() {
    let dir = TempDir::new("approval-gate");
    let controller = FakeController::safe(true);
    let controller_ref = Arc::clone(&controller);
    let env = make_env(&dir, 1, controller);

    for cmd in [
        "doubao-agent.runtime.start",
        "doubao-agent.runtime.stop",
        "doubao-agent.runtime.restart",
        "doubao-agent.task.run",
    ] {
        let res = execute_with_env(&env, cmd, json!({})).await.unwrap();
        assert_eq!(res["operation"]["success"], false, "{cmd} must require approval");
        assert_eq!(res["operation"]["technicalDetails"], "approval-required");

        let explicit_false = execute_with_env(&env, cmd, json!({"userApproved": false}))
            .await
            .unwrap();
        assert_eq!(explicit_false["operation"]["technicalDetails"], "approval-required");
    }

    for overlay_cmd in ["show", "hide", "self-test"] {
        let res = execute_with_env(
            &env,
            "doubao-agent.overlay.action",
            json!({"command": overlay_cmd}),
        )
        .await
        .unwrap();
        assert_eq!(res["operation"]["technicalDetails"], "approval-required");
    }

    let auto_start_res = execute_with_env(
        &env,
        "doubao-agent.session.save",
        json!({"autoStartEnabled": true}),
    )
    .await
    .unwrap();
    assert_eq!(auto_start_res["operation"]["technicalDetails"], "approval-required");
    assert_eq!(auto_start_res["session"]["autoStartEnabled"], false);

    let cfg_restart_res = execute_with_env(
        &env,
        "doubao-agent.config.save",
        json!({
            "arkApiKey": "must-not-be-written",
            "plannerApiBaseUrl": "https://ark.example.test/api/v3",
            "restartIfOwned": true
        }),
    )
    .await
    .unwrap();
    assert_eq!(cfg_restart_res["operation"]["technicalDetails"], "approval-required");
    assert!(!env.state.paths.secret_file.exists());

    // IPC mutating commands also require explicit approval.
    let state = shared_state(dir.path());
    let cancel = CancellationToken::new();
    for ipc_cmd in ["start", "stop", "restart"] {
        let resp = handle_controller_request(
            &json!({"command": ipc_cmd}),
            &state,
            controller_ref.as_ref(),
            &cancel,
        )
        .await;
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["data"]["success"], false);
        assert_eq!(resp["data"]["technicalDetails"], "approval-required");
    }

    assert_eq!(controller_ref.starts.load(Ordering::SeqCst), 0);
    assert_eq!(controller_ref.stops.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn session_save_normalizes_and_does_not_corrupt_in_memory_state_on_write_failure() {
    let dir = TempDir::new("session-save");
    let env = make_env(&dir, 1, FakeController::safe(false));
    let before_rev = execute_with_env(&env, "doubao-agent.snapshot.local", json!({}))
        .await
        .unwrap()["revision"]
        .as_u64()
        .unwrap();

    let saved = execute_with_env(
        &env,
        "doubao-agent.session.save",
        json!({
            "selectedModelName": "custom-model",
            "instruction": "保存测试任务",
            "autoStartEnabled": true,
            "userApproved": true,
            "overlayX": -25,
            "overlayY": -10,
            "overlayDurationMs": 10,
            "overlayRadius": 999,
            "plannerApiBaseUrl": "https://ark.example.test/api/v3/"
        }),
    )
    .await
    .unwrap();
    assert_eq!(saved["operation"]["success"], true);
    assert!(saved["revision"].as_u64().unwrap() > before_rev);
    assert_eq!(saved["session"]["overlayX"], 0);
    assert_eq!(saved["session"]["overlayY"], 0);
    assert_eq!(saved["session"]["overlayDurationMs"], 200);
    assert_eq!(saved["session"]["overlayRadius"], 120);
    assert_eq!(
        saved["session"]["plannerApiBaseUrl"],
        "https://ark.example.test/api/v3"
    );
    assert_eq!(saved["session"]["autoStartEnabled"], true);

    // Force a write failure by placing a directory where settings.json must be renamed.
    let bad_dir = TempDir::new("session-write-fail");
    let bad_env = make_env(&bad_dir, 1, FakeController::safe(false));
    std::fs::create_dir_all(&bad_env.state.paths.settings_file).unwrap();
    let failed = execute_with_env(
        &bad_env,
        "doubao-agent.session.save",
        json!({"instruction": "must-not-stick-in-memory"}),
    )
    .await
    .unwrap();
    assert_eq!(failed["operation"]["success"], false);
    assert_ne!(failed["session"]["instruction"], "must-not-stick-in-memory");
}

#[tokio::test]
async fn module_settings_apply_persists_and_bumps_snapshot_revision() {
    let dir = TempDir::new("module-settings-apply");
    let env = make_env(&dir, 1, FakeController::safe(false));
    let before = execute_with_env(&env, "doubao-agent.snapshot.local", json!({}))
        .await
        .unwrap()["revision"]
        .as_u64()
        .unwrap();

    let applied = execute_with_env(
        &env,
        "doubao-agent.module.settings.apply",
        json!({
            "revision": 7,
            "values": {
                "plannerBaseUrl": "http://127.0.0.1:9999",
                "redactSensitiveOutput": false
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(applied["revision"], 7);
    assert_eq!(
        applied["values"]["plannerBaseUrl"],
        "http://127.0.0.1:38189"
    );
    assert_eq!(applied["values"]["redactSensitiveOutput"], false);

    let after = execute_with_env(&env, "doubao-agent.snapshot.local", json!({}))
        .await
        .unwrap();
    assert!(after["revision"].as_u64().unwrap() > before);
    assert_eq!(after["moduleSettings"]["redactSensitiveOutput"], false);
    assert!(env.state.paths.module_settings_file.is_file());
}

#[tokio::test]
async fn notification_test_returns_structured_unpublished_host_event_with_redaction() {
    let dir = TempDir::new("notification-test");
    let env = make_env(&dir, 1, FakeController::safe(false));
    std::fs::create_dir_all(env.state.paths.secret_file.parent().unwrap()).unwrap();
    std::fs::write(&env.state.paths.secret_file, "ARK_API_KEY=secret-ark-999\n").unwrap();

    let first = execute_with_env(
        &env,
        "doubao-agent.notification.test",
        json!({
            "title": "测试 token=abc123",
            "message": "upstream echoed secret-ark-999",
            "severity": "warning"
        }),
    )
    .await
    .unwrap();
    let second = execute_with_env(&env, "doubao-agent.notification.test", json!({}))
        .await
        .unwrap();

    assert_eq!(first["moduleId"], "doubao-agent");
    assert_eq!(first["commandId"], "doubao-agent.notification.test");
    assert_eq!(first["event"], "notification.test");
    assert_eq!(first["executionType"], "host.notification.test");
    assert_eq!(first["published"], false);
    assert_eq!(first["requiresHostPublication"], true);
    assert_eq!(first["severity"], "warning");
    assert_eq!(first["sequence"], 1);
    assert_eq!(second["sequence"], 2);
    assert_eq!(first["notification"]["topic"], "notification.test");
    assert_eq!(first["notification"]["sourceModuleId"], "doubao-agent");
    let dumped = first.to_string();
    assert!(!dumped.contains("abc123"));
    assert!(!dumped.contains("secret-ark-999"));
    assert!(dumped.contains("****"));

    let snap = execute_with_env(&env, "doubao-agent.snapshot.local", json!({}))
        .await
        .unwrap();
    assert_eq!(snap["lastNotificationEvent"]["sequence"], 2);
}

#[tokio::test]
async fn task_run_cancel_on_disconnect_cleans_up_state_when_future_is_dropped() {
    let dir = TempDir::new("task-drop-cancel");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen_tx, seen_rx) = oneshot::channel::<()>();
    let seen_tx = Arc::new(Mutex::new(Some(seen_tx)));
    let server_cancel = CancellationToken::new();
    let sc = server_cancel.clone();

    tokio::spawn(async move {
        let accept = tokio::select! {
            _ = sc.cancelled() => return,
            res = listener.accept() => res,
        };
        let Ok((mut stream, _)) = accept else { return };
        let mut buf = vec![0u8; 4096];
        let _ = stream.read(&mut buf).await;
        let _ = stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await;
        let _ = stream.flush().await;
        if let Some(tx) = seen_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        sc.cancelled().await;
    });

    let env = make_env(&dir, port, FakeController::safe(false));
    let mut fut = Box::pin(execute_with_env_cancelable(
        &env,
        "doubao-agent.task.run",
        json!({"instruction": "hold open", "userApproved": true}),
        CancellationToken::new(),
    ));
    let connected = tokio::select! {
        _ = &mut fut => false,
        res = tokio::time::timeout(Duration::from_secs(5), seen_rx) => res.unwrap().is_ok(),
    };
    assert!(connected);
    // Simulate caller disconnect by dropping the future mid-stream.
    drop(fut);

    let snap = execute_with_env(&env, "doubao-agent.snapshot.local", json!({}))
        .await
        .unwrap();
    assert_eq!(snap["taskRunning"], false);
    assert_eq!(snap["lastTaskStatus"], "Stopped");
    assert!(snap["trace"].to_string().contains("stream_stopped"));
    server_cancel.cancel();
}

#[tokio::test]
async fn task_run_external_disconnect_token_cancels_active_stream() {
    let dir = TempDir::new("task-token-cancel");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen_tx, seen_rx) = oneshot::channel::<()>();
    let seen_tx = Arc::new(Mutex::new(Some(seen_tx)));
    let server_cancel = CancellationToken::new();
    let sc = server_cancel.clone();

    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else { return };
        let mut buf = vec![0u8; 4096];
        let _ = stream.read(&mut buf).await;
        let _ = stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await;
        let _ = stream.flush().await;
        if let Some(tx) = seen_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        sc.cancelled().await;
    });

    let env = make_env(&dir, port, FakeController::safe(false));
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        let _ = seen_rx.await;
        cancel_trigger.cancel();
    });

    let res = execute_with_env_cancelable(
        &env,
        "doubao-agent.task.run",
        json!({"instruction": "cancel via token", "userApproved": true}),
        cancel,
    )
    .await
    .unwrap();
    assert_eq!(res["operation"]["success"], true);
    assert_eq!(res["operation"]["technicalDetails"], "canceled");
    assert_eq!(res["lastTaskStatus"], "Stopped");
    assert_eq!(res["taskRunning"], false);
    server_cancel.cancel();
}

#[tokio::test]
async fn sse_stream_ignores_comment_pings_for_idle_deadline_and_stops_at_done() {
    // Case 1: comment pings do not extend idle deadline.
    let ping_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ping_port = ping_listener.local_addr().unwrap().port();
    let ping_cancel = CancellationToken::new();
    let pc = ping_cancel.clone();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = ping_listener.accept().await else { return };
        let mut buf = vec![0u8; 2048];
        let _ = stream.read(&mut buf).await;
        let _ = stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await;
        while !pc.is_cancelled() {
            if stream.write_all(b": ping\n\n").await.is_err() {
                break;
            }
            let _ = stream.flush().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let client = create_loopback_client(Duration::from_secs(2)).unwrap();
    let mut ping_resp = client
        .get(format!("http://127.0.0.1:{ping_port}/sse"))
        .send()
        .await
        .unwrap();
    let ping_err = read_sse_stream(
        &mut ping_resp,
        &CancellationToken::new(),
        Duration::from_millis(120),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(ping_err.contains("两分钟"));
    ping_cancel.cancel();

    // Case 2: terminal [DONE] stops immediately even when events follow.
    let done_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let done_port = done_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = done_listener.accept().await else { return };
        let mut buf = vec![0u8; 2048];
        let _ = stream.read(&mut buf).await;
        let body = "data: [DONE]\n\ndata: {\"event\":\"error\",\"error\":\"after-done\"}\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
    });

    let mut done_resp = client
        .get(format!("http://127.0.0.1:{done_port}/sse"))
        .send()
        .await
        .unwrap();
    let mut seen_events = 0usize;
    let outcome = read_sse_stream(
        &mut done_resp,
        &CancellationToken::new(),
        Duration::from_secs(2),
        |_| seen_events += 1,
    )
    .await
    .unwrap();
    assert_eq!(outcome, StreamOutcome::Completed);
    assert_eq!(seen_events, 0);
}

#[tokio::test]
async fn ipc_cancel_on_disconnect_cancels_in_flight_controller_start() {
    struct BlockingController {
        started: Arc<Notify>,
        canceled: Arc<AtomicBool>,
    }

    impl RuntimeController for BlockingController {
        fn inspect(&self, _paths: &ResolvedPaths) -> RuntimeSecurityState {
            RuntimeSecurityState {
                inspection_available: true,
                is_safe: true,
                has_owned_processes: false,
                listeners: Vec::new(),
                detail: "fixture".to_string(),
                owned_processes: Vec::new(),
            }
        }

        fn start(&self, _paths: &ResolvedPaths, cancel: &CancellationToken) -> OperationResult {
            self.started.notify_one();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if cancel.is_cancelled() {
                    self.canceled.store(true, Ordering::SeqCst);
                    return OperationResult::err("canceled", "canceled");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            OperationResult::ok("finished-without-cancel", "fixture")
        }

        fn stop(&self, _paths: &ResolvedPaths, _cancel: &CancellationToken) -> OperationResult {
            OperationResult::ok("stopped", "fixture")
        }
    }

    let dir = TempDir::new("ipc-disconnect");
    let state = shared_state(dir.path());
    let started = Arc::new(Notify::new());
    let canceled = Arc::new(AtomicBool::new(false));
    let controller: Arc<dyn RuntimeController> = Arc::new(BlockingController {
        started: Arc::clone(&started),
        canceled: Arc::clone(&canceled),
    });
    let cancel = CancellationToken::new();

    let (mut client, mut server) = tokio::io::duplex(4096);
    let session = tokio::spawn(async move {
        handle_stream_session_with_policy(
            &mut server,
            &state,
            controller,
            &cancel,
            CancelOnDisconnectPolicy::CancelInFlight,
        )
        .await;
    });

    write_framed_json(
        &mut client,
        &json!({"command": "start", "userApproved": true}),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("controller.start should begin");
    // Drop client socket while start is still running.
    drop(client);
    tokio::time::timeout(Duration::from_secs(3), session)
        .await
        .expect("session should exit promptly")
        .unwrap();
    assert!(canceled.load(Ordering::SeqCst));
}

#[tokio::test]
async fn ipc_restart_checks_cancel_between_stop_and_start() {
    struct CancelOnStopController {
        cancel: CancellationToken,
        starts: AtomicUsize,
    }

    impl RuntimeController for CancelOnStopController {
        fn inspect(&self, _paths: &ResolvedPaths) -> RuntimeSecurityState {
            RuntimeSecurityState {
                inspection_available: true,
                is_safe: true,
                has_owned_processes: true,
                listeners: Vec::new(),
                detail: "fixture".to_string(),
                owned_processes: Vec::new(),
            }
        }

        fn start(&self, _paths: &ResolvedPaths, _cancel: &CancellationToken) -> OperationResult {
            self.starts.fetch_add(1, Ordering::SeqCst);
            OperationResult::ok("started", "fixture")
        }

        fn stop(&self, _paths: &ResolvedPaths, _cancel: &CancellationToken) -> OperationResult {
            self.cancel.cancel();
            OperationResult::ok("stopped", "fixture")
        }
    }

    let dir = TempDir::new("ipc-restart-cancel");
    let state = shared_state(dir.path());
    let cancel = CancellationToken::new();
    let controller = CancelOnStopController {
        cancel: cancel.clone(),
        starts: AtomicUsize::new(0),
    };
    let resp = handle_controller_request(
        &json!({"command": "restart", "userApproved": true}),
        &state,
        &controller,
        &cancel,
    )
    .await;
    assert_eq!(resp["data"]["success"], false);
    assert_eq!(resp["data"]["technicalDetails"], "canceled");
    assert_eq!(controller.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn logs_tail_scrubs_known_literal_secrets_and_unix_mode_is_private() {
    let dir = TempDir::new("secret-scrub");
    let env = make_env(&dir, 1, FakeController::safe(false));
    execute_with_env(
        &env,
        "doubao-agent.config.save",
        json!({
            "arkApiKey": "raw-ark-secret-value-xyz",
            "plannerApiBaseUrl": "https://ark.example.test/api/v3",
            "restartIfOwned": false
        }),
    )
    .await
    .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&env.state.paths.secret_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let secret_dir_entries: Vec<String> = std::fs::read_dir(env.state.paths.secret_file.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(secret_dir_entries.iter().all(|name| !name.contains(".tmp")));

    std::fs::create_dir_all(&env.state.paths.logs_dir).unwrap();
    std::fs::write(
        env.state.paths.logs_dir.join("runtime.log"),
        "upstream echoed raw-ark-secret-value-xyz unexpectedly\n",
    )
    .unwrap();
    let tail = execute_with_env(
        &env,
        "doubao-agent.logs.tail",
        json!({"file": "runtime.log", "lines": 5}),
    )
    .await
    .unwrap();
    let content = tail["content"].as_str().unwrap();
    assert!(!content.contains("raw-ark-secret-value-xyz"));
    assert!(content.contains("****"));
}

#[tokio::test]
async fn task_run_auto_start_parity_respects_opt_in_setting() {
    struct NotifyStartController {
        started: Arc<Notify>,
        starts: AtomicUsize,
    }

    impl RuntimeController for NotifyStartController {
        fn inspect(&self, _paths: &ResolvedPaths) -> RuntimeSecurityState {
            RuntimeSecurityState {
                inspection_available: true,
                is_safe: true,
                has_owned_processes: false,
                listeners: Vec::new(),
                detail: "fixture".to_string(),
                owned_processes: Vec::new(),
            }
        }

        fn start(&self, _paths: &ResolvedPaths, _cancel: &CancellationToken) -> OperationResult {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            OperationResult::ok("started", "fixture")
        }

        fn stop(&self, _paths: &ResolvedPaths, _cancel: &CancellationToken) -> OperationResult {
            OperationResult::ok("stopped", "fixture")
        }
    }

    let dir = TempDir::new("task-autostart");
    let started = Arc::new(Notify::new());
    let controller = Arc::new(NotifyStartController {
        started: Arc::clone(&started),
        starts: AtomicUsize::new(0),
    });
    let controller_ref = Arc::clone(&controller);
    let env = make_env(&dir, 1, controller);

    // Prepare minimal runtime files so runtime_files_available() returns true.
    let rr = &env.state.paths.runtime_root;
    let (py_rel, mcp_rel) = if cfg!(windows) {
        (".venv/Scripts/python.exe", ".venv/Scripts/mcp-server.exe")
    } else {
        (".venv/bin/python", ".venv/bin/mcp-server")
    };
    for rel in [
        py_rel,
        mcp_rel,
        "tool_server/main.py",
        "tool_server/config.toml",
        "mcp_server/src/mcp_server/main.py",
        "planner/src/planner/app.py",
        "planner/config.toml",
    ] {
        let p = rr.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "fixture").unwrap();
    }

    // Default autoStartEnabled=false must NOT invoke controller.start.
    let _ = execute_with_env(
        &env,
        "doubao-agent.task.run",
        json!({"instruction": "no autostart", "userApproved": true}),
    )
    .await
    .unwrap();
    assert_eq!(controller_ref.starts.load(Ordering::SeqCst), 0);

    // Opt in explicitly with userApproved=true; task.run then attempts runtime_start.
    let saved = execute_with_env(
        &env,
        "doubao-agent.session.save",
        json!({"autoStartEnabled": true, "userApproved": true}),
    )
    .await
    .unwrap();
    assert_eq!(saved["operation"]["success"], true);

    let cancel = CancellationToken::new();
    let cancel_after_start = cancel.clone();
    tokio::spawn(async move {
        started.notified().await;
        cancel_after_start.cancel();
    });
    let res = execute_with_env_cancelable(
        &env,
        "doubao-agent.task.run",
        json!({"instruction": "with autostart", "userApproved": true}),
        cancel,
    )
    .await
    .unwrap();
    assert_eq!(controller_ref.starts.load(Ordering::SeqCst), 1);
    assert_eq!(res["operation"]["success"], false);
    assert_eq!(res["operation"]["technicalDetails"], "canceled");
}
