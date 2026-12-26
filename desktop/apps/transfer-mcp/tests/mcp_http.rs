//! Enum serialization, MCP schema, grace cancellation, and loopback HTTP security/protocol tests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mpt_transfer_mcp::http::{bind_loopback, is_valid_loopback_host, serve_listener};
use mpt_transfer_mcp::invoker::{
    BoxFuture, CancelSignal, EventSubscription, InvokerError, InvokerFactory, TransferAccess,
    TransferInvoker,
};
use mpt_transfer_mcp::tools::{CloudMode, CloudProvider, CredentialKind, RelayRoute, tool_definitions};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef";

struct DummySub;

impl EventSubscription for DummySub {
    fn next_event<'a>(
        &'a mut self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Option<bool>, InvokerError>> {
        Box::pin(async { Ok(None) })
    }
}

struct RecordingInvoker {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    fail_default: bool,
}

impl TransferInvoker for RecordingInvoker {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        args: Value,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        self.calls.lock().unwrap().push((command.to_owned(), args));
        let fail_default = self.fail_default;
        let cmd = command.to_owned();
        Box::pin(async move {
            if cmd == "file-transfer.cloud.accounts.default" && fail_default {
                return Err(InvokerError::Command("account missing".to_owned()));
            }
            if cmd == "file-transfer.assistant.inspect" {
                return Ok(json!({ "identity": { "conversationKey": "shared:test" }, "items": [] }));
            }
            if cmd == "file-transfer.assistant.devices" {
                return Ok(json!({ "devices": [{ "deviceId": "dev-1", "name": "Phone" }] }));
            }
            Ok(json!({ "ok": true, "command": cmd }))
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async { Ok(Box::new(DummySub) as Box<dyn EventSubscription>) })
    }
}

fn recording_access(fail_default: bool) -> (Arc<TransferAccess>, Arc<Mutex<Vec<(String, Value)>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let calls_ref = calls.clone();
    let factory: InvokerFactory = Arc::new(move || {
        let calls = calls_ref.clone();
        Box::pin(async move {
            Ok(Arc::new(RecordingInvoker {
                calls,
                fail_default,
            }) as Arc<dyn TransferInvoker>)
        })
    });
    (Arc::new(TransferAccess::with_factory(factory)), calls)
}

async fn send_raw_http(addr: std::net::SocketAddr, raw: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, head.to_owned(), body.to_owned())
}

#[test]
fn enums_serialize_exact_wire_tokens_and_reject_integers_and_booleans() {
    assert_eq!(serde_json::to_string(&RelayRoute::Auto).unwrap(), "\"auto\"");
    assert_eq!(serde_json::to_string(&RelayRoute::Quark).unwrap(), "\"quark\"");
    assert_eq!(
        serde_json::from_str::<RelayRoute>("\"quark\"").unwrap(),
        RelayRoute::Quark
    );

    assert_eq!(serde_json::to_string(&CloudMode::Auto).unwrap(), "\"auto\"");
    assert_eq!(
        serde_json::to_string(&CloudMode::CloudOnly).unwrap(),
        "\"cloud-only\""
    );
    assert_eq!(
        serde_json::to_string(&CloudMode::PublicRelay).unwrap(),
        "\"public-relay\""
    );
    assert_eq!(
        serde_json::from_str::<CloudMode>("\"cloud-only\"").unwrap(),
        CloudMode::CloudOnly
    );

    assert_eq!(
        serde_json::to_string(&CloudProvider::Quark).unwrap(),
        "\"quark\""
    );
    assert_eq!(
        serde_json::to_string(&CloudProvider::Baidu).unwrap(),
        "\"baidu\""
    );
    assert_eq!(
        serde_json::from_str::<CloudProvider>("\"baidu\"").unwrap(),
        CloudProvider::Baidu
    );

    assert_eq!(
        serde_json::to_string(&CredentialKind::Cookie).unwrap(),
        "\"cookie\""
    );
    assert_eq!(
        serde_json::to_string(&CredentialKind::RefreshToken).unwrap(),
        "\"refreshToken\""
    );
    assert_eq!(
        serde_json::from_str::<CredentialKind>("\"refreshToken\"").unwrap(),
        CredentialKind::RefreshToken
    );

    assert!(serde_json::from_str::<CloudMode>("1").is_err());
    assert!(serde_json::from_str::<CloudProvider>("0").is_err());
    assert!(serde_json::from_str::<RelayRoute>("true").is_err());
    assert!(serde_json::from_str::<CredentialKind>("\"unknown\"").is_err());
}

#[test]
fn tool_schemas_advertise_all_18_tools_and_expected_string_enums() {
    let tools = tool_definitions();
    assert_eq!(tools.len(), 18);

    let find = |name: &str| {
        tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("missing tool {name}"))
    };

    assert_eq!(
        find("mpt_cloud_select")["inputSchema"]["properties"]["mode"]["enum"],
        json!(["auto", "cloud-only", "public-relay"])
    );
    assert_eq!(
        find("mpt_cloud_complete")["inputSchema"]["properties"]["kind"]["enum"],
        json!(["cookie", "refreshToken"])
    );
    assert_eq!(
        find("mpt_cloud_authorize")["inputSchema"]["properties"]["provider"]["enum"],
        json!(["quark", "baidu"])
    );
    assert_eq!(
        find("mpt_send_shared")["inputSchema"]["properties"]["via"]["enum"],
        json!(["auto", "quark"])
    );
    assert_eq!(find("mpt_cancel")["annotations"]["destructiveHint"], true);
    assert_eq!(find("mpt_drop_revoke")["annotations"]["destructiveHint"], true);
    assert_eq!(find("mpt_status")["annotations"]["readOnlyHint"], true);
}

#[test]
fn loopback_host_validation_is_strict() {
    assert!(is_valid_loopback_host("127.0.0.1"));
    assert!(is_valid_loopback_host("127.0.0.1:17843"));
    assert!(!is_valid_loopback_host("localhost"));
    assert!(!is_valid_loopback_host("localhost:17843"));
    assert!(!is_valid_loopback_host("[::1]:17843"));
    assert!(!is_valid_loopback_host("127.0.0.1:"));
    assert!(!is_valid_loopback_host("127.0.0.1:0"));
    assert!(!is_valid_loopback_host("127.0.0.1:99999"));
    assert!(!is_valid_loopback_host("127.0.0.1.evil.test"));
}

#[tokio::test]
async fn cloud_select_chains_default_then_preferences_and_stops_on_error() {
    let (ok_access, ok_calls) = recording_access(false);
    let res = mpt_transfer_mcp::tools::call_tool(
        &ok_access,
        "mpt_cloud_select",
        json!({ "account_id": "acc-1", "mode": "public-relay" }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!res.is_error);
    let recorded: Vec<String> = ok_calls
        .lock()
        .unwrap()
        .iter()
        .map(|(c, _)| c.clone())
        .collect();
    assert_eq!(
        recorded,
        vec![
            "file-transfer.cloud.accounts.default",
            "file-transfer.cloud.accounts.preferences",
        ]
    );

    let (err_access, err_calls) = recording_access(true);
    let err_res = mpt_transfer_mcp::tools::call_tool(
        &err_access,
        "mpt_cloud_select",
        json!({ "account_id": "missing", "mode": "cloud-only" }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(err_res.is_error);
    let recorded_err: Vec<String> = err_calls
        .lock()
        .unwrap()
        .iter()
        .map(|(c, _)| c.clone())
        .collect();
    assert_eq!(recorded_err, vec!["file-transfer.cloud.accounts.default"]);
}

struct GraceProbeInvoker {
    mutating_saw_cancel: Arc<AtomicBool>,
}

impl TransferInvoker for GraceProbeInvoker {
    fn invoke<'a>(
        &'a self,
        _command: &'a str,
        _args: Value,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        let saw = self.mutating_saw_cancel.clone();
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            if cancel.is_cancelled() {
                saw.store(true, Ordering::SeqCst);
                return Err(InvokerError::Cancelled);
            }
            Ok(json!({ "itemId": "item-1", "cancelled": true }))
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async { Ok(Box::new(DummySub) as Box<dyn EventSubscription>) })
    }
}

#[tokio::test]
async fn mutating_command_grace_ignores_request_cancel_after_dispatch() {
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let saw_ref = saw_cancel.clone();
    let factory: InvokerFactory = Arc::new(move || {
        let saw = saw_ref.clone();
        Box::pin(async move {
            Ok(Arc::new(GraceProbeInvoker {
                mutating_saw_cancel: saw,
            }) as Arc<dyn TransferInvoker>)
        })
    });
    let access = Arc::new(
        TransferAccess::with_factory(factory).with_mutating_grace_timeout(Duration::from_secs(2)),
    );
    let cancel = CancelSignal::new();
    let cancel_later = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        cancel_later.cancel();
    });

    let args = vec!["cancel".to_owned(), "--item".to_owned(), "item-1".to_owned()];
    let res = access.call(&args, cancel).await;
    assert!(matches!(res, Err(InvokerError::Cancelled)));
    assert!(!saw_cancel.load(Ordering::SeqCst));
}

#[tokio::test]
async fn http_enforces_security_and_serves_mcp_protocol() {
    let listener = bind_loopback(0).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (access, _calls) = recording_access(false);
    let shutdown = CancelSignal::new();
    let server = tokio::spawn(serve_listener(
        listener,
        TEST_SECRET.to_owned(),
        access,
        shutdown.clone(),
    ));

    // Origin header rejected with 403 even with valid auth.
    let (status, _, _) = send_raw_http(
        addr,
        &format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {TEST_SECRET}\r\nConnection: close\r\n\r\n",
            addr.port()
        ),
    )
    .await;
    assert_eq!(status, 403);

    // DNS alias Host rejected with 403.
    let (status, _, _) = send_raw_http(
        addr,
        &format!(
            "GET /health HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Bearer {TEST_SECRET}\r\nConnection: close\r\n\r\n",
            addr.port()
        ),
    )
    .await;
    assert_eq!(status, 403);

    // Missing or wrong bearer token rejected with 401.
    let (status, _, _) = send_raw_http(
        addr,
        &format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer wrong\r\nConnection: close\r\n\r\n",
            addr.port()
        ),
    )
    .await;
    assert_eq!(status, 401);

    // Valid /health returns readiness JSON.
    let (status, _, body) = send_raw_http(
        addr,
        &format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {TEST_SECRET}\r\nConnection: close\r\n\r\n",
            addr.port()
        ),
    )
    .await;
    assert_eq!(status, 200);
    let health: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(health["status"], "ready");
    assert_eq!(health["sessions"], 0);

    // GET/DELETE /mcp return 405 with Allow: POST.
    for method in ["GET", "DELETE"] {
        let (status, head, _) = send_raw_http(
            addr,
            &format!(
                "{method} /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {TEST_SECRET}\r\nConnection: close\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        assert_eq!(status, 405);
        assert!(head.to_ascii_lowercase().contains("allow: post"));
    }

    // Helper for POST /mcp.
    let post_mcp = |accept: &str, payload: &str| {
        let port = addr.port();
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TEST_SECRET}\r\nContent-Type: application/json\r\nAccept: {accept}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        async move { send_raw_http(addr, &req).await }
    };

    // initialize negotiates protocol version.
    let (status, _, body) = post_mcp(
        "application/json",
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
    )
    .await;
    assert_eq!(status, 200);
    let init: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    // notifications/initialized returns 202 with empty body.
    let (status, _, body) = post_mcp(
        "application/json",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    assert_eq!(status, 202);
    assert!(body.is_empty());

    // tools/list returns all 18 tools.
    let (status, _, body) =
        post_mcp("application/json", r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
    assert_eq!(status, 200);
    let listed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 18);

    // tools/call with text/event-stream-only Accept returns SSE frame.
    let (status, head, body) = post_mcp(
        "text/event-stream",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"mpt_status","arguments":{}}}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert!(head.to_ascii_lowercase().contains("content-type: text/event-stream"));
    let data_line = body
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("SSE data line");
    let called: Value = serde_json::from_str(data_line).unwrap();
    assert_eq!(called["result"]["isError"], false);
    assert_eq!(called["result"]["structuredContent"]["ok"], true);

    // Integer enum argument rejected with -32602.
    let (status, _, body) = post_mcp(
        "application/json",
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"mpt_cloud_select","arguments":{"account_id":"a1","mode":1}}}"#,
    )
    .await;
    assert_eq!(status, 200);
    let bad_enum: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(bad_enum["error"]["code"], -32602);

    // Malformed JSON returns 400 with -32700.
    let (status, _, body) = post_mcp("application/json", "{not-json").await;
    assert_eq!(status, 400);
    let parse_err: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parse_err["error"]["code"], -32700);

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}
