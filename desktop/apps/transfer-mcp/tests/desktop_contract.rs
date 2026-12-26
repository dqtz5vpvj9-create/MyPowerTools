//! Desktop integration contract tests driving `mpt-transfer-mcp` (CLI + MCP tool surface)
//! directly against the real integrated `mpt-transfer` Rust backend in isolated temp dirs.
//!
//! Uses `MemorySecretStore`, loopback `NetworkHook`, and temporary directories only.
//! Never accesses home data, OS credentials, or live accounts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mpt_transfer::{
    MODULE_ID, MemorySecretStore, NetworkHook, SecretStore, TransferOverrides, execute,
    memory_secret_store, register_overrides, shutdown, subscribe_events,
};
use mpt_transfer_mcp::cli::run_with_invoker;
use mpt_transfer_mcp::invoker::{
    BoxFuture, CancelSignal, EventSubscription, InvokerError, InvokerFactory, TransferAccess,
    TransferInvoker,
};
use mpt_transfer_mcp::tools;
use serde_json::{Value, json};
use tokio::sync::broadcast;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mpt-c07-mcp-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct LoopbackNetwork {
    listen_port: u16,
    peer_ports: Mutex<HashMap<String, u16>>,
}

impl LoopbackNetwork {
    fn new(listen_port: u16) -> Arc<Self> {
        Arc::new(Self {
            listen_port,
            peer_ports: Mutex::new(HashMap::new()),
        })
    }
}

impl NetworkHook for LoopbackNetwork {
    fn local_addresses(&self) -> Vec<String> {
        vec!["127.0.0.1".to_owned()]
    }

    fn listen_port(&self) -> u16 {
        self.listen_port
    }

    fn peer_port(&self, device_id: &str, _address: &str) -> u16 {
        self.peer_ports
            .lock()
            .unwrap()
            .get(device_id)
            .copied()
            .unwrap_or(self.listen_port)
    }

    fn disable_system_discovery(&self) -> bool {
        true
    }
}

struct RealBackendInvoker {
    root: PathBuf,
}

struct RealEventSub {
    rx: broadcast::Receiver<mpt_transfer::TransferEvent>,
}

impl EventSubscription for RealEventSub {
    fn next_event<'a>(
        &'a mut self,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Option<bool>, InvokerError>> {
        Box::pin(async move {
            loop {
                tokio::select! {
                    () = cancel.cancelled() => return Err(InvokerError::Cancelled),
                    res = self.rx.recv() => match res {
                        Ok(evt) if evt.event_type == "file-transfer.assistant.changed" => {
                            return Ok(Some(true));
                        }
                        Ok(_) => continue,
                        Err(broadcast::error::RecvError::Lagged(_)) => return Ok(Some(true)),
                        Err(broadcast::error::RecvError::Closed) => return Ok(None),
                    }
                }
            }
        })
    }
}

impl TransferInvoker for RealBackendInvoker {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        args: Value,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        let root = self.root.clone();
        let command = command.to_owned();
        Box::pin(async move {
            let fut = execute(&root, &command, args);
            tokio::select! {
                res = fut => res.map_err(|e| InvokerError::Command(e.to_string())),
                () = cancel.cancelled() => Err(InvokerError::Cancelled),
            }
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        _cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        let root = self.root.clone();
        Box::pin(async move {
            let rx = subscribe_events(&root).ok_or_else(|| {
                InvokerError::Transport("Event stream unavailable for data root.".to_owned())
            })?;
            Ok(Box::new(RealEventSub { rx }) as Box<dyn EventSubscription>)
        })
    }
}

fn setup_backend(label: &str, name: &str) -> (TempDir, Arc<MemorySecretStore>, Arc<TransferAccess>) {
    let dir = TempDir::new(label);
    let secrets = memory_secret_store();
    let net = LoopbackNetwork::new(0);
    register_overrides(
        dir.path(),
        TransferOverrides {
            secret_store: Some(Arc::clone(&secrets) as Arc<dyn SecretStore>),
            network: Some(Arc::clone(&net) as Arc<dyn NetworkHook>),
            device_name: Some(name.to_owned()),
            local_addresses: Some(vec!["127.0.0.1".to_owned()]),
            ..Default::default()
        },
    )
    .expect("register overrides");
    let root = dir.path().to_path_buf();
    let factory: InvokerFactory = Arc::new(move || {
        let root = root.clone();
        Box::pin(async move {
            Ok(Arc::new(RealBackendInvoker { root }) as Arc<dyn TransferInvoker>)
        })
    });
    let access = Arc::new(TransferAccess::with_factory(factory));
    (dir, secrets, access)
}

#[tokio::test]
async fn mcp_tools_execute_against_real_integrated_transfer_backend() {
    let (dir_a, secrets_a, access_a) = setup_backend("a", "Desktop Alpha");
    let (dir_b, _secrets_b, access_b) = setup_backend("b", "Laptop Beta");

    // 1. Cold status / devices / conversations against real backend.
    let status = tools::call_tool(&access_a, "mpt_status", json!({}), CancelSignal::new())
        .await
        .unwrap();
    assert!(!status.is_error, "{}", status.text);
    assert_eq!(status.structured_content["ok"], true);
    let conv_key = status.structured_content["data"]["identity"]["conversationKey"]
        .as_str()
        .expect("shared conversationKey")
        .to_owned();
    assert!(conv_key.starts_with("shared:"));

    let devices = tools::call_tool(&access_a, "mpt_devices", json!({}), CancelSignal::new())
        .await
        .unwrap();
    assert!(!devices.is_error, "{}", devices.text);
    assert!(devices.structured_content["data"]["devices"].is_array());

    let convs = tools::call_tool(
        &access_a,
        "mpt_conversations",
        json!({}),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!convs.is_error, "{}", convs.text);
    assert_eq!(
        convs.structured_content["data"]["shared"]["conversationKey"],
        conv_key
    );

    // 2. Pair A <- B via private file; secret code must never appear in tool output.
    let pair_b = execute(dir_b.path(), "file-transfer.pairing", json!({}))
        .await
        .unwrap();
    let pair_code = pair_b["code"].as_str().unwrap().to_owned();
    let pair_file = dir_a.join("pair-b.txt");
    std::fs::write(&pair_file, &pair_code).unwrap();
    let paired = tools::call_tool(
        &access_a,
        "mpt_pair_device",
        json!({ "invitation_file": pair_file.to_string_lossy() }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!paired.is_error, "{}", paired.text);
    assert!(!paired.text.contains(&pair_code));
    let peer_b_id = paired.structured_content["data"]["deviceId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        secrets_a
            .read(MODULE_ID, &format!("peer-{peer_b_id}"))
            .unwrap()
            .is_some()
    );
    assert!(!dir_a.join("secrets.json").exists());

    // 3. Export private invite via CLI (0o600 on Unix, omits code), then join B <- A.
    let invite_file = dir_a.join("invite-a.txt");
    let invoker_a = RealBackendInvoker {
        root: dir_a.path().to_path_buf(),
    };
    let invite_out = run_with_invoker(
        &[
            "invite".to_owned(),
            "--output".to_owned(),
            invite_file.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ],
        &invoker_a,
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert_eq!(invite_out.exit_code, 0, "{}", invite_out.stderr);
    let invite_code = std::fs::read_to_string(&invite_file).unwrap();
    assert!(invite_code.starts_with("mpt://assistant/"));
    assert!(!invite_out.stdout.contains(&invite_code));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&invite_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let joined = tools::call_tool(
        &access_b,
        "mpt_join_shared",
        json!({ "invitation_file": invite_file.to_string_lossy() }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!joined.is_error, "{}", joined.text);
    assert!(!joined.text.contains(&invite_code));
    assert_eq!(joined.structured_content["data"]["joined"], true);

    // 4. Shared send (no wait), receipts query (unconfirmed -> exit 0, confirmed=false), cancel, repeat cancel (refused).
    let sent = tools::call_tool(
        &access_a,
        "mpt_send_shared",
        json!({
            "text": "contract smoke message",
            "via": "auto",
            "wait_for_receipt": false
        }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!sent.is_error, "{}", sent.text);
    assert_eq!(sent.structured_content["data"]["accepted"], true);
    let item_id = sent.structured_content["data"]["itemIds"][0]
        .as_str()
        .unwrap()
        .to_owned();

    let receipts = tools::call_tool(
        &access_a,
        "mpt_receipts",
        json!({ "item_ids": [item_id], "receiver": peer_b_id }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!receipts.is_error, "{}", receipts.text);
    assert_eq!(receipts.structured_content["data"]["confirmed"], false);

    let cancelled = tools::call_tool(
        &access_a,
        "mpt_cancel",
        json!({ "item_id": item_id }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!cancelled.is_error, "{}", cancelled.text);
    assert_eq!(cancelled.structured_content["data"]["cancelled"], true);

    // Wait briefly so backend state settles, then verify terminal cancelled item reports exit 1 on receipts.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let after_cancel = tools::call_tool(
        &access_a,
        "mpt_receipts",
        json!({ "item_ids": [item_id], "receiver": peer_b_id }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(after_cancel.is_error);
    assert_eq!(after_cancel.structured_content["error"]["code"], "delivery_failed");

    let refused = tools::call_tool(
        &access_a,
        "mpt_cancel",
        json!({ "item_id": item_id }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(refused.is_error);
    assert_eq!(refused.structured_content["error"]["code"], "cancellation_refused");

    // 5. Cloud accounts inspect, authorize begin, and cloud_select stop-on-missing-account.
    let cloud = tools::call_tool(
        &access_a,
        "mpt_cloud_accounts",
        json!({}),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!cloud.is_error, "{}", cloud.text);
    assert!(cloud.structured_content["data"]["providers"].is_array());
    assert!(cloud.structured_content["data"]["preferences"].is_object());

    let auth = tools::call_tool(
        &access_a,
        "mpt_cloud_authorize",
        json!({ "provider": "quark" }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!auth.is_error, "{}", auth.text);
    assert_eq!(auth.structured_content["data"]["state"], "waiting");
    assert_eq!(auth.structured_content["data"]["providerId"], "quark");
    let op_id = auth.structured_content["data"]["operationId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(op_id.len(), 32);

    let missing_default = tools::call_tool(
        &access_a,
        "mpt_cloud_select",
        json!({ "account_id": "nonexistent", "mode": "cloud-only" }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(missing_default.is_error);

    // 6. WebDrop create -> list -> revoke -> second revoke refused.
    let drop_src = dir_a.join("drop-contract.txt");
    std::fs::write(&drop_src, b"mcp webdrop contract").unwrap();
    let created = tools::call_tool(
        &access_a,
        "mpt_drop_create",
        json!({
            "file": drop_src.to_string_lossy(),
            "ttl_seconds": 120,
            "max_downloads": 1
        }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!created.is_error, "{}", created.text);
    let drop_id = created.structured_content["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let listed = tools::call_tool(&access_a, "mpt_drop_list", json!({}), CancelSignal::new())
        .await
        .unwrap();
    assert!(!listed.is_error, "{}", listed.text);
    assert_eq!(listed.structured_content["data"]["listening"], true);
    assert!(
        listed.structured_content["data"]["drops"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == drop_id)
    );

    let revoked = tools::call_tool(
        &access_a,
        "mpt_drop_revoke",
        json!({ "drop_id": drop_id }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(!revoked.is_error, "{}", revoked.text);
    assert_eq!(revoked.structured_content["data"]["revoked"], true);

    let revoked_again = tools::call_tool(
        &access_a,
        "mpt_drop_revoke",
        json!({ "drop_id": drop_id }),
        CancelSignal::new(),
    )
    .await
    .unwrap();
    assert!(revoked_again.is_error);
    assert_eq!(
        revoked_again.structured_content["error"]["code"],
        "drop_not_found"
    );

    shutdown(dir_a.path()).await.unwrap();
    shutdown(dir_b.path()).await.unwrap();
}
