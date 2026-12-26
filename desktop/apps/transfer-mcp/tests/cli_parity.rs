//! Deterministic parity tests mirroring `src/MyPowerTools.Tests/TransferCli.Tests.cs`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mpt_transfer_mcp::cli::{evaluate_receipts, run_with_invoker};
use mpt_transfer_mcp::invoker::{
    BoxFuture, CancelSignal, EventSubscription, InvokerError, TransferInvoker,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

fn svec<const N: usize>(items: [&str; N]) -> Vec<String> {
    items.into_iter().map(str::to_owned).collect()
}

fn snapshot(state: &str, receipt_device: &str) -> Value {
    let receipts = if receipt_device.is_empty() {
        json!([])
    } else {
        json!([{
            "itemId": "item-1",
            "deviceId": receipt_device,
            "savedAt": "2026-09-30T00:00:00Z",
        }])
    };
    json!({
        "items": [{
            "id": "item-1",
            "state": state,
            "targetDeviceId": "pixel",
            "receipts": receipts,
        }]
    })
}

fn temp_secret_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "mpt-transfer-cli-{label}-{}-{nanos}",
        std::process::id()
    ))
}

struct PendingSubscription {
    on_drop: Option<Arc<AtomicBool>>,
}

impl Drop for PendingSubscription {
    fn drop(&mut self) {
        if let Some(flag) = &self.on_drop {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

impl EventSubscription for PendingSubscription {
    fn next_event<'a>(
        &'a mut self,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Option<bool>, InvokerError>> {
        Box::pin(async move {
            cancel.cancelled().await;
            Err(InvokerError::Cancelled)
        })
    }
}

struct EmptySubscription;

impl EventSubscription for EmptySubscription {
    fn next_event<'a>(
        &'a mut self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Option<bool>, InvokerError>> {
        Box::pin(async { Ok(None) })
    }
}

struct FakeInvoker {
    snapshot: Value,
    commands: Mutex<Vec<String>>,
    last_args: Mutex<Option<Value>>,
}

impl FakeInvoker {
    fn new(snapshot: Value) -> Self {
        Self {
            snapshot,
            commands: Mutex::new(Vec::new()),
            last_args: Mutex::new(None),
        }
    }

    fn commands(&self) -> Vec<String> {
        self.commands.lock().unwrap().clone()
    }

    fn last_args(&self) -> Option<Value> {
        self.last_args.lock().unwrap().clone()
    }
}

impl TransferInvoker for FakeInvoker {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        args: Value,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        self.commands.lock().unwrap().push(command.to_owned());
        *self.last_args.lock().unwrap() = Some(args);
        let result = if command.ends_with("assistant.cancel") {
            json!({ "itemId": "item-1", "cancelled": true })
        } else if command.ends_with("devices") {
            json!({ "devices": [{ "deviceId": "pixel", "name": "Pixel" }] })
        } else {
            self.snapshot.clone()
        };
        Box::pin(async move { Ok(result) })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async { Ok(Box::new(PendingSubscription { on_drop: None }) as Box<dyn EventSubscription>) })
    }
}

struct DisconnectFake {
    subscribed: Arc<Notify>,
    disposed: Arc<AtomicBool>,
    commands: Mutex<Vec<String>>,
}

impl TransferInvoker for DisconnectFake {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        _args: Value,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        self.commands.lock().unwrap().push(command.to_owned());
        let snap = snapshot("queued", "");
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(InvokerError::Cancelled);
            }
            Ok(snap)
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        self.subscribed.notify_waiters();
        let disposed = self.disposed.clone();
        Box::pin(async move {
            Ok(Box::new(PendingSubscription {
                on_drop: Some(disposed),
            }) as Box<dyn EventSubscription>)
        })
    }
}

#[tokio::test]
async fn disconnect_releases_receipt_subscription_without_cancelling_transfer() {
    let subscribed = Arc::new(Notify::new());
    let disposed = Arc::new(AtomicBool::new(false));
    let invoker = Arc::new(DisconnectFake {
        subscribed: subscribed.clone(),
        disposed: disposed.clone(),
        commands: Mutex::new(Vec::new()),
    });
    let cancel = CancelSignal::new();
    let cancel_task = cancel.clone();
    let inv_task = invoker.clone();
    let waiter = tokio::spawn(async move {
        let args = svec(["wait", "--item", "item-1", "--timeout", "600"]);
        run_with_invoker(&args, inv_task.as_ref(), cancel_task).await
    });

    tokio::time::timeout(Duration::from_secs(5), subscribed.notified())
        .await
        .expect("subscription started");
    cancel.cancel();

    let result = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("wait finished")
        .expect("task joined");
    assert!(matches!(result, Err(InvokerError::Cancelled)));
    assert!(disposed.load(Ordering::SeqCst));
    assert!(
        !invoker
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "file-transfer.assistant.cancel")
    );
}

#[test]
fn queue_and_other_member_do_not_confirm_requested_receiver() {
    let (summary, code) =
        evaluate_receipts(&snapshot("stored", "laptop"), &svec(["item-1"]), Some("pixel"), true)
            .unwrap();
    assert_eq!(code, 3);
    assert_eq!(summary["confirmed"], false);
    assert_eq!(summary["timedOut"], true);
}

#[test]
fn receiver_receipt_confirms_even_if_state_still_stored() {
    let (summary, code) =
        evaluate_receipts(&snapshot("stored", "pixel"), &svec(["item-1"]), Some("pixel"), true)
            .unwrap();
    assert_eq!(code, 0);
    assert_eq!(summary["confirmed"], true);
    assert_eq!(summary["timedOut"], false);
}

#[test]
fn terminal_failure_does_not_become_timeout() {
    for state in ["failed", "cancelled"] {
        let (summary, code) =
            evaluate_receipts(&snapshot(state, ""), &svec(["item-1"]), Some("pixel"), true)
                .unwrap();
        assert_eq!(code, 1);
        assert_eq!(summary["timedOut"], false);
    }
}

#[tokio::test]
async fn private_quark_fails_before_enqueue_and_writes_one_json_object() {
    let invoker = FakeInvoker::new(snapshot("queued", ""));
    let args = svec(["send", "--to", "pixel", "--text", "hello", "--via", "quark", "--json"]);
    let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
    assert_eq!(outcome.exit_code, 2);
    assert!(invoker.commands().is_empty());
    let lines: Vec<&str> = outcome.stdout.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 1);
    let parsed: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(parsed["ok"], false);
}

#[tokio::test]
async fn wait_timeout_does_not_cancel_durable_item() {
    let invoker = FakeInvoker::new(snapshot("queued", ""));
    let args = svec(["wait", "--item", "item-1", "--from", "pixel", "--timeout", "0.03", "--json"]);
    let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
    assert_eq!(outcome.exit_code, 3);
    assert!(!invoker.commands().iter().any(|c| c == "file-transfer.assistant.cancel"));
    let parsed: Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(parsed["data"]["timedOut"], true);
}

#[tokio::test]
async fn cancel_uses_existing_module_command() {
    let invoker = FakeInvoker::new(snapshot("queued", ""));
    let args = svec(["cancel", "--item", "item-1", "--json"]);
    let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(invoker.commands(), vec!["file-transfer.assistant.cancel"]);
    assert_eq!(invoker.last_args().unwrap()["itemId"], "item-1");
}

#[tokio::test]
async fn invalid_wait_timeout_does_not_enqueue() {
    for bad in ["-1", "1e20", "4294968", "NaN"] {
        let invoker = FakeInvoker::new(snapshot("queued", ""));
        let args = svec(["send", "--to", "pixel", "--text", "hello", "--wait", "--timeout", bad, "--json"]);
        let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
        assert_eq!(outcome.exit_code, 2, "timeout={bad}");
        assert!(invoker.commands().is_empty(), "timeout={bad}");
    }
}

#[tokio::test]
async fn wait_accepts_only_requested_receiver_and_stops_subscription() {
    let invoker = FakeInvoker::new(snapshot("stored", "pixel"));
    let args = svec(["wait", "--item", "item-1", "--from", "pixel", "--json"]);
    let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
    assert_eq!(outcome.exit_code, 0);
    let parsed: Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(parsed["data"]["confirmed"], true);
}

#[tokio::test]
async fn help_needs_no_runner() {
    let invoker = FakeInvoker::new(snapshot("queued", ""));
    for cmd in ["help", "--help", "-h"] {
        let args = svec([cmd]);
        let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
        assert_eq!(outcome.exit_code, 0);
        let parsed: Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert_eq!(parsed["command"], "help");
        assert!(invoker.commands().is_empty());
    }
}

#[tokio::test]
async fn public_room_actions_use_server_authorization_without_invitation() {
    for action in ["join", "leave", "private"] {
        let invoker = FakeInvoker::new(snapshot("queued", ""));
        let args = svec(["public", action, "--json"]);
        let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(
            invoker.commands(),
            vec![
                format!("file-transfer.assistant.public.{action}"),
                "file-transfer.assistant.inspect".to_owned(),
            ]
        );
    }
}

#[tokio::test]
async fn public_relay_preference_bypasses_cloud_without_removing_account() {
    let invoker = FakeInvoker::new(snapshot("queued", ""));
    let args = svec(["cloud", "preferences", "--mode", "public-relay", "--json"]);
    let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(invoker.commands(), vec!["file-transfer.cloud.accounts.preferences"]);
    let last = invoker.last_args().unwrap();
    assert_eq!(last["mode"], "publicRelay");
    assert!(last.get("accountId").is_none());
}

#[tokio::test]
async fn public_receipts_do_not_require_private_pairing() {
    let invoker = FakeInvoker::new(snapshot("stored", "public-phone"));
    let args = svec(["receipts", "--item", "item-1", "--from", "public-phone", "--json"]);
    let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
    assert_eq!(outcome.exit_code, 0);
    let parsed: Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(parsed["data"]["confirmed"], true);
}

#[tokio::test]
async fn secret_invitation_routes_without_printing_code() {
    for (op, expected_cmd) in [
        ("pair", "file-transfer.pair.import"),
        ("join", "file-transfer.assistant.link.import"),
    ] {
        let path = temp_secret_path(&format!("inv-{op}"));
        let secret = "private-invitation-secret";
        std::fs::write(&path, secret).unwrap();
        let invoker = FakeInvoker::new(snapshot("queued", ""));
        let args = svec([op, "--code-file", path.to_str().unwrap(), "--json"]);
        let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(invoker.commands(), vec![expected_cmd]);
        assert_eq!(invoker.last_args().unwrap()["code"], secret);
        assert!(!outcome.stdout.contains(secret));
        assert!(!outcome.stderr.contains(secret));
    }
}

struct SecretFailure;

impl TransferInvoker for SecretFailure {
    fn invoke<'a>(
        &'a self,
        _command: &'a str,
        args: Value,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        let leak = args
            .get("code")
            .or_else(|| args.get("credential"))
            .and_then(Value::as_str)
            .unwrap_or("secret")
            .to_owned();
        Box::pin(async move { Err(InvokerError::Command(leak)) })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async { Ok(Box::new(EmptySubscription) as Box<dyn EventSubscription>) })
    }
}

#[tokio::test]
async fn secret_operations_suppress_backend_details() {
    let secret = "private-invitation-secret";
    let path = temp_secret_path("sec-err");
    std::fs::write(&path, secret).unwrap();
    for args in [
        svec(["pair", "--code-file", path.to_str().unwrap(), "--json"]),
        svec(["join", "--code-file", path.to_str().unwrap(), "--json"]),
        svec([
            "cloud",
            "complete",
            "--operation",
            "op-1",
            "--credential-file",
            path.to_str().unwrap(),
            "--kind",
            "cookie",
            "--json",
        ]),
    ] {
        let outcome = run_with_invoker(&args, &SecretFailure, CancelSignal::new()).await.unwrap();
        assert_eq!(outcome.exit_code, 1);
        assert!(!outcome.stdout.contains(secret));
        assert!(!outcome.stderr.contains(secret));
    }
    let _ = std::fs::remove_file(&path);
}

struct ExportFake {
    include_code: bool,
    fail: bool,
    command: Mutex<Option<String>>,
}

impl TransferInvoker for ExportFake {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        _args: Value,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        *self.command.lock().unwrap() = Some(command.to_owned());
        let include_code = self.include_code;
        let fail = self.fail;
        Box::pin(async move {
            if fail {
                return Err(InvokerError::Command("private-invitation-secret".to_owned()));
            }
            Ok(json!({
                "code": if include_code { json!("private-invitation-secret") } else { Value::Null },
                "name": "Desktop",
                "linkState": "waiting",
            }))
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async { Ok(Box::new(EmptySubscription) as Box<dyn EventSubscription>) })
    }
}

#[tokio::test]
async fn invite_writes_private_file_and_omits_code_from_json() {
    let path = temp_secret_path("invite-ok");
    let invoker = ExportFake {
        include_code: true,
        fail: false,
        command: Mutex::new(None),
    };
    let args = svec(["invite", "--output", path.to_str().unwrap(), "--json"]);
    let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
    let written = std::fs::read_to_string(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let _ = std::fs::remove_file(&path);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        invoker.command.lock().unwrap().as_deref(),
        Some("file-transfer.assistant.link.export")
    );
    assert_eq!(written, "private-invitation-secret");
    let parsed: Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert!(parsed["data"].get("code").is_none());
    assert!(!outcome.stdout.contains("private-invitation-secret"));
    assert!(!outcome.stderr.contains("private-invitation-secret"));
}

#[tokio::test]
async fn invite_missing_code_or_backend_failure_does_not_create_file() {
    for backend_failure in [false, true] {
        let path = temp_secret_path(&format!("invite-err-{backend_failure}"));
        let invoker = ExportFake {
            include_code: false,
            fail: backend_failure,
            command: Mutex::new(None),
        };
        let args = svec(["invite", "--output", path.to_str().unwrap(), "--json"]);
        let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
        assert_eq!(outcome.exit_code, 1);
        assert!(!path.exists());
        assert!(!outcome.stdout.contains("private-invitation-secret"));
        assert!(!outcome.stderr.contains("private-invitation-secret"));
    }
}

struct QuarkFake {
    enqueued: AtomicBool,
}

impl TransferInvoker for QuarkFake {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        _args: Value,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        if command.ends_with("cloud.accounts.inspect") {
            return Box::pin(async {
                Ok(json!({
                    "preferences": {
                        "mode": "cloudOnly",
                        "defaultAccountId": "quark-account",
                        "transferAvailable": false,
                    },
                    "accounts": [{
                        "id": "quark-account",
                        "providerId": "quark",
                        "status": "ready",
                    }]
                }))
            });
        }
        if command.ends_with("assistant.inspect") {
            return Box::pin(async {
                Ok(json!({ "identity": { "conversationKey": "shared:self-test" } }))
            });
        }
        assert_eq!(command, "file-transfer.assistant.send");
        self.enqueued.store(true, Ordering::SeqCst);
        Box::pin(async {
            Ok(json!({
                "accepted": true,
                "itemIds": ["first-quark-item"],
                "targetDeviceId": Value::Null,
            }))
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async { Ok(Box::new(EmptySubscription) as Box<dyn EventSubscription>) })
    }
}

#[tokio::test]
async fn quark_first_publish_discovers_capability_after_enqueue() {
    let path = temp_secret_path("quark-first");
    std::fs::write(&path, "first attachment").unwrap();
    let invoker = QuarkFake {
        enqueued: AtomicBool::new(false),
    };
    let args = svec([
        "send",
        "--conversation",
        "shared",
        "--file",
        path.to_str().unwrap(),
        "--via",
        "quark",
        "--json",
    ]);
    let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(outcome.exit_code, 0);
    assert!(invoker.enqueued.load(Ordering::SeqCst));
    let parsed: Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(parsed["data"]["accepted"], true);
}

struct RejectedCancel;

impl TransferInvoker for RejectedCancel {
    fn invoke<'a>(
        &'a self,
        _command: &'a str,
        _args: Value,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        Box::pin(async { Ok(json!({ "itemId": "already-saved", "cancelled": false })) })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async { Ok(Box::new(EmptySubscription) as Box<dyn EventSubscription>) })
    }
}

#[tokio::test]
async fn refused_cancellation_does_not_report_success() {
    let args = svec(["cancel", "--item", "already-saved", "--json"]);
    let outcome = run_with_invoker(&args, &RejectedCancel, CancelSignal::new()).await.unwrap();
    assert_eq!(outcome.exit_code, 1);
    let parsed: Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"]["code"], "cancellation_refused");
    assert_eq!(parsed["data"]["cancelled"], false);
}

struct SendWaitFailure {
    slow_inspect: bool,
    send_count: AtomicUsize,
    cancelled: AtomicBool,
}

impl TransferInvoker for SendWaitFailure {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        _args: Value,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        if command.ends_with("devices") {
            return Box::pin(async {
                Ok(json!({ "devices": [{ "deviceId": "pixel", "name": "Pixel" }] }))
            });
        }
        if command.ends_with("assistant.send") {
            self.send_count.fetch_add(1, Ordering::SeqCst);
            return Box::pin(async {
                Ok(json!({ "accepted": true, "itemIds": ["accepted-item"] }))
            });
        }
        if command.ends_with("assistant.cancel") {
            self.cancelled.store(true, Ordering::SeqCst);
        }
        let slow = self.slow_inspect;
        Box::pin(async move {
            if slow {
                cancel.cancelled().await;
                return Err(InvokerError::Cancelled);
            }
            Err(InvokerError::Transport(
                "Receipt transport disconnected.".to_owned(),
            ))
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async { Ok(Box::new(PendingSubscription { on_drop: None }) as Box<dyn EventSubscription>) })
    }
}

#[tokio::test]
async fn accepted_send_preserves_ids_when_receipt_wait_fails() {
    for slow_inspect in [false, true] {
        let invoker = SendWaitFailure {
            slow_inspect,
            send_count: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        };
        let args = svec([
            "send",
            "--to",
            "pixel",
            "--text",
            "queued once",
            "--wait",
            "--timeout",
            "0.03",
            "--json",
        ]);
        let outcome = run_with_invoker(&args, &invoker, CancelSignal::new()).await.unwrap();
        assert_ne!(outcome.exit_code, 0);
        let parsed: Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["data"]["itemIds"][0], "accepted-item");
        assert_eq!(parsed["data"]["accepted"], true);
        assert_eq!(parsed["error"]["code"], "receipt_wait_failed");
        assert_eq!(invoker.send_count.load(Ordering::SeqCst), 1);
        assert!(!invoker.cancelled.load(Ordering::SeqCst));
    }
}

struct DropRevokeFail;

impl TransferInvoker for DropRevokeFail {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        _args: Value,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        assert_eq!(command, "file-transfer.drop.revoke");
        Box::pin(async { Ok(json!({ "revoked": false })) })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async { Ok(Box::new(EmptySubscription) as Box<dyn EventSubscription>) })
    }
}

#[tokio::test]
async fn drop_validation_and_revoke_refusal() {
    let invoker = FakeInvoker::new(snapshot("queued", ""));
    let path = temp_secret_path("drop-file");
    std::fs::write(&path, "payload").unwrap();
    let bad_ttl = svec(["drop", "create", "--file", path.to_str().unwrap(), "--ttl", "10"]);
    assert_eq!(
        run_with_invoker(&bad_ttl, &invoker, CancelSignal::new())
            .await
            .unwrap()
            .exit_code,
        2
    );
    let _ = std::fs::remove_file(&path);

    let revoked = run_with_invoker(&svec(["drop", "revoke", "--id", "d1"]), &DropRevokeFail, CancelSignal::new())
        .await
        .unwrap();
    assert_eq!(revoked.exit_code, 1);
    let parsed: Value = serde_json::from_str(&revoked.stdout).unwrap();
    assert_eq!(parsed["error"]["code"], "drop_not_found");
}

#[tokio::test]
async fn shared_send_omits_null_conversation_key_and_empty_text() {
    let path = temp_secret_path("shared-null-key");
    std::fs::write(&path, "payload").unwrap();
    let invoker = FakeInvoker::new(json!({ "identity": { "conversationKey": Value::Null } }));
    let args = svec([
        "send",
        "--conversation",
        "shared",
        "--file",
        path.to_str().unwrap(),
        "--json",
    ]);
    let outcome = run_with_invoker(&args, &invoker, CancelSignal::new())
        .await
        .unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(outcome.exit_code, 0);
    let last = invoker.last_args().unwrap();
    assert!(last.get("conversationKey").is_none());
    assert!(last.get("text").is_none());
    assert!(last["paths"].is_array());
}
