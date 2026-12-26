//! Desktop integration contract tests (UI <-> real `mpt-transfer` backend) and
//! CPUI 0.4.3 Offscreen rendering tests for `mpt-transfer-ui`.
//!
//! Uses isolated temporary directories, `MemorySecretStore`, and loopback `NetworkHook` only.
//! Never accesses home data, OS credentials, or live accounts.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mpt_transfer::{
    MODULE_ID, MemorySecretStore, NetworkHook, SecretStore, TransferOverrides, execute,
    list_commands, memory_secret_store, register_overrides, shutdown,
};
use mpt_transfer_ui::{commands, preview};
use mpt_transfer_ui::model::{AppState, AssistantItemState};
use serde_json::{Value, json};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mpt-c07-ui-{label}-{}-{seq}",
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

fn setup_root(label: &str, name: &str) -> (TempDir, Arc<MemorySecretStore>) {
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
    (dir, secrets)
}

fn annotate(command: &str, mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.insert("_command".to_owned(), Value::String(command.to_owned()));
        obj.insert("_busy".to_owned(), Value::Bool(false));
        value
    } else {
        json!({
            "_command": command,
            "_busy": false,
            "files": value,
        })
    }
}

#[test]
fn ui_command_table_matches_integrated_backend_exactly() {
    let ui_set: BTreeSet<&str> = commands::ALL_COMMANDS.iter().copied().collect();
    let backend_set: BTreeSet<&str> = list_commands().iter().copied().collect();
    assert_eq!(ui_set, backend_set);
    assert_eq!(ui_set.len(), 52);
}

#[tokio::test]
async fn ui_commands_and_snapshots_match_real_integrated_backend() {
    let (dir_a, secrets_a) = setup_root("a", "UI Alpha");
    let (dir_b, _secrets_b) = setup_root("b", "UI Beta");
    let mut state = AppState::default();

    // 1. Inspect (legacy & assistant)
    let legacy_inspect = execute(dir_a.path(), commands::INSPECT, json!({}))
        .await
        .unwrap();
    state.apply_snapshot(&annotate(commands::INSPECT, legacy_inspect));
    assert!(state.legacy.loaded);
    assert!(!state.legacy.local_device_id.is_empty());

    let assistant_inspect = execute(dir_a.path(), commands::ASSISTANT_INSPECT, json!({}))
        .await
        .unwrap();
    state.apply_snapshot(&annotate(commands::ASSISTANT_INSPECT, assistant_inspect));
    assert!(state.assistant.loaded);
    let shared_key = state.assistant.shared_conversation_key().to_owned();
    assert!(shared_key.starts_with("shared:"));

    // 2. Pairing flow (pairing -> preview -> import) with redacted Debug output.
    let pair_b = execute(dir_b.path(), commands::PAIRING, json!({}))
        .await
        .unwrap();
    let pair_code = pair_b["code"].as_str().unwrap().to_owned();
    let mut peer_state = AppState::default();
    peer_state.apply_snapshot(&annotate(commands::PAIRING, pair_b));
    assert!(!format!("{:?}", peer_state.legacy).contains(&pair_code));

    let preview = execute(
        dir_a.path(),
        commands::PAIR_PREVIEW,
        json!({ "code": pair_code }),
    )
    .await
    .unwrap();
    state.apply_snapshot(&annotate(commands::PAIR_PREVIEW, preview));
    assert!(
        state
            .legacy
            .last_pair_preview
            .as_deref()
            .is_some_and(|p| p.contains("UI Beta"))
    );

    let imported = execute(
        dir_a.path(),
        commands::PAIR_IMPORT,
        json!({ "code": pair_code }),
    )
    .await
    .unwrap();
    let peer_b_id = imported["deviceId"].as_str().unwrap().to_owned();
    state.apply_snapshot(&annotate(commands::PAIR_IMPORT, imported));
    assert!(
        secrets_a
            .read(MODULE_ID, &format!("peer-{peer_b_id}"))
            .unwrap()
            .is_some()
    );
    assert!(!dir_a.join("secrets.json").exists());

    // 3. Link export -> preview -> import.
    let link_a = execute(dir_a.path(), commands::ASSISTANT_LINK_EXPORT, json!({}))
        .await
        .unwrap();
    let link_code = link_a["code"].as_str().unwrap().to_owned();
    let link_preview = execute(
        dir_b.path(),
        commands::ASSISTANT_LINK_PREVIEW,
        json!({ "code": link_code }),
    )
    .await
    .unwrap();
    peer_state.apply_snapshot(&annotate(commands::ASSISTANT_LINK_PREVIEW, link_preview));
    assert!(
        peer_state
            .legacy
            .last_link_preview
            .as_deref()
            .is_some_and(|p| p.contains("own-devices"))
    );

    let link_import = execute(
        dir_b.path(),
        commands::ASSISTANT_LINK_IMPORT,
        json!({ "code": link_code }),
    )
    .await
    .unwrap();
    peer_state.apply_snapshot(&annotate(commands::ASSISTANT_LINK_IMPORT, link_import));
    assert!(peer_state.assistant.identity.linked);

    // 4. Draft preferences update/inspect + send + open + cancel + storage inspect.
    let attach_file = dir_a.join("sample-ui.txt");
    std::fs::write(&attach_file, b"transfer-ui contract payload").unwrap();
    let prefs_args = commands::preferences_update_args(
        &shared_key,
        "draft hello",
        &[attach_file.to_string_lossy().into_owned()],
        None,
    );
    let prefs_res = execute(
        dir_a.path(),
        commands::ASSISTANT_PREFERENCES_UPDATE,
        prefs_args,
    )
    .await
    .unwrap();
    state.apply_snapshot(&annotate(commands::ASSISTANT_PREFERENCES_UPDATE, prefs_res));
    assert_eq!(state.drafts[&shared_key].draft_text, "draft hello");

    let send_args = commands::assistant_send_args(
        Some("ui contract msg"),
        &[attach_file.to_string_lossy().into_owned()],
        None,
        Some(&shared_key),
    );
    let send_res = execute(dir_a.path(), commands::ASSISTANT_SEND, send_args)
        .await
        .unwrap();
    let item_ids: Vec<String> = send_res["itemIds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    assert_eq!(item_ids.len(), 2);
    state.apply_snapshot(&annotate(commands::ASSISTANT_SEND, send_res));
    assert!(!state.last_notice_is_error);

    let open_res = execute(
        dir_a.path(),
        commands::ASSISTANT_OPEN,
        json!({ "itemId": item_ids[0] }),
    )
    .await
    .unwrap();
    state.apply_snapshot(&annotate(commands::ASSISTANT_OPEN, open_res));
    assert_eq!(
        state.last_opened_text.as_ref().map(|(_, t)| t.as_str()),
        Some("ui contract msg")
    );

    let cancel_res = execute(
        dir_a.path(),
        commands::ASSISTANT_CANCEL,
        json!({ "itemId": item_ids[0] }),
    )
    .await
    .unwrap();
    state.apply_snapshot(&annotate(commands::ASSISTANT_CANCEL, cancel_res));
    assert!(!state.last_notice_is_error);

    let refreshed = execute(dir_a.path(), commands::ASSISTANT_INSPECT, json!({}))
        .await
        .unwrap();
    state.apply_snapshot(&annotate(commands::ASSISTANT_INSPECT, refreshed));
    let cancelled_item = state
        .assistant
        .items
        .iter()
        .find(|i| i.id == item_ids[0])
        .unwrap();
    assert_eq!(cancelled_item.state, AssistantItemState::Cancelled);

    let storage = execute(dir_a.path(), commands::ASSISTANT_STORAGE_INSPECT, json!({}))
        .await
        .unwrap();
    state.apply_snapshot(&annotate(commands::ASSISTANT_STORAGE_INSPECT, storage));
    assert!(state.storage.loaded);

    // 5. Cloud accounts inspect + authorize.begin without nativeAuthorizationAvailable.
    let cloud = execute(dir_a.path(), commands::CLOUD_ACCOUNTS_INSPECT, json!({}))
        .await
        .unwrap();
    state.apply_snapshot(&annotate(commands::CLOUD_ACCOUNTS_INSPECT, cloud));
    assert!(state.cloud.loaded);
    assert!(!state.cloud.providers.is_empty());

    let begin_args = commands::cloud_authorize_begin_args("quark", None);
    assert_eq!(begin_args, json!({ "providerId": "quark" }));
    let begin_res = execute(
        dir_a.path(),
        commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN,
        begin_args,
    )
    .await
    .unwrap();
    state.apply_snapshot(&annotate(commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN, begin_res));
    let op_id = state
        .cloud
        .active_operation
        .as_ref()
        .expect("operation tracked")
        .operation_id
        .clone();

    let status_res = execute(
        dir_a.path(),
        commands::CLOUD_ACCOUNTS_AUTHORIZE_STATUS,
        json!({ "operationId": op_id }),
    )
    .await
    .unwrap();
    state.apply_snapshot(&annotate(
        commands::CLOUD_ACCOUNTS_AUTHORIZE_STATUS,
        status_res,
    ));

    let cancel_auth = execute(
        dir_a.path(),
        commands::CLOUD_ACCOUNTS_AUTHORIZE_CANCEL,
        json!({ "operationId": op_id }),
    )
    .await
    .unwrap();
    state.apply_snapshot(&annotate(
        commands::CLOUD_ACCOUNTS_AUTHORIZE_CANCEL,
        cancel_auth,
    ));
    assert_eq!(
        state.cloud.active_operation.as_ref().unwrap().state,
        "cancelled"
    );

    // 6. WebDrop create -> list -> revoke.
    let drop_create = execute(
        dir_a.path(),
        commands::DROP_CREATE,
        commands::drop_create_args(&attach_file.to_string_lossy(), 120, 1),
    )
    .await
    .unwrap();
    let drop_id = drop_create["id"].as_str().unwrap().to_owned();
    state.apply_snapshot(&annotate(commands::DROP_CREATE, drop_create));
    assert!(state.webdrop.listening);

    let drop_list = execute(dir_a.path(), commands::DROP_LIST, json!({}))
        .await
        .unwrap();
    state.apply_snapshot(&annotate(commands::DROP_LIST, drop_list));
    assert!(state.webdrop.drops.iter().any(|d| d.id == drop_id));

    let drop_revoke = execute(
        dir_a.path(),
        commands::DROP_REVOKE,
        json!({ "id": drop_id }),
    )
    .await
    .unwrap();
    state.apply_snapshot(&annotate(commands::DROP_REVOKE, drop_revoke));
    assert!(!state.webdrop.drops.iter().any(|d| d.id == drop_id && d.active));

    // 7. Configure + receive start/stop + openlist stop + sanitized error check.
    let cfg_res = execute(
        dir_a.path(),
        commands::CONFIGURE,
        json!({ "listenAddress": "127.0.0.1", "maxReceiveGiB": 10 }),
    )
    .await
    .unwrap();
    state.apply_snapshot(&annotate(commands::CONFIGURE, cfg_res));
    assert!(!state.last_notice_is_error);

    let recv_on = execute(dir_a.path(), commands::RECEIVE_START, json!({}))
        .await
        .unwrap();
    state.apply_snapshot(&annotate(commands::RECEIVE_START, recv_on));
    assert!(state.assistant.receiving);

    let recv_off = execute(dir_a.path(), commands::RECEIVE_STOP, json!({}))
        .await
        .unwrap();
    state.apply_snapshot(&annotate(commands::RECEIVE_STOP, recv_off));
    assert!(!state.assistant.receiving);

    let ol_stop = execute(dir_a.path(), commands::OPENLIST_STOP, json!({}))
        .await
        .unwrap();
    state.apply_snapshot(&annotate(commands::OPENLIST_STOP, ol_stop));
    assert!(!state.legacy.open_list_running);

    let ol_err = execute(
        dir_a.path(),
        commands::OPENLIST_CONNECT,
        json!({ "url": "http://127.0.0.1:15244/dav/local/mpt" }),
    )
    .await
    .unwrap_err();
    let safe_err = commands::sanitize_error(commands::OPENLIST_CONNECT, &ol_err.to_string());
    assert!(!safe_err.is_empty());

    shutdown(dir_a.path()).await.unwrap();
    shutdown(dir_b.path()).await.unwrap();
}

fn decode_code_json(code: &str, prefix: &str) -> Value {
    let body = code
        .strip_prefix(prefix)
        .unwrap_or_else(|| panic!("expected code starting with {prefix}"));
    let bytes = preview::decode_base64url(body).expect("code payload should decode as base64url");
    serde_json::from_slice(&bytes).expect("code payload should be valid JSON")
}

fn assert_no_secret_exposure(label: &str, text: &str, secrets: &[&str]) {
    for secret in secrets {
        assert!(
            !secret.is_empty(),
            "{label}: expected non-empty secret fixture"
        );
        assert!(
            !text.contains(secret),
            "{label}: secret material leaked into projected output"
        );
    }
}

#[tokio::test]
async fn pair_and_link_previews_preserve_device_names_and_hide_keys() {
    let (dir_a, _secrets_a) = setup_root("preview-a", "UI Alpha");
    let (dir_b, _secrets_b) = setup_root("preview-b", "UI Beta");
    let mut state_a = AppState::default();
    let mut state_b = AppState::default();

    // Forward pairing preview: B exports -> A previews "UI Beta".
    let pair_b = execute(dir_b.path(), commands::PAIRING, json!({}))
        .await
        .unwrap();
    let pair_b_code = pair_b["code"].as_str().unwrap().to_owned();
    let pair_b_payload = decode_code_json(&pair_b_code, preview::PAIR_PREFIX);
    let pair_b_token = pair_b_payload["token"].as_str().unwrap().to_owned();
    let pair_b_deposit_key = pair_b_payload["inbox"]["depositKey"]
        .as_str()
        .unwrap()
        .to_owned();
    let pair_b_secrets = [
        pair_b_code.as_str(),
        pair_b_token.as_str(),
        pair_b_deposit_key.as_str(),
    ];

    let local_pair_b = preview::describe(&pair_b_code).expect("local pair preview B");
    assert!(local_pair_b.valid);
    assert_eq!(local_pair_b.kind, Some(preview::CodeKind::Pair));
    assert!(local_pair_b.message.contains("UI Beta"));
    assert_no_secret_exposure("local pair preview B", &local_pair_b.message, &pair_b_secrets);

    let preview_b = execute(
        dir_a.path(),
        commands::PAIR_PREVIEW,
        json!({ "code": &pair_b_code }),
    )
    .await
    .unwrap();
    assert_eq!(preview_b["name"].as_str(), Some("UI Beta"));
    for forbidden in ["token", "depositKey", "ownerKey", "key", "password", "code"] {
        assert!(
            preview_b.get(forbidden).is_none(),
            "forward pair preview exposed field '{forbidden}'"
        );
    }
    assert_no_secret_exposure(
        "backend pair preview B",
        &preview_b.to_string(),
        &pair_b_secrets,
    );

    state_b.apply_snapshot(&annotate(commands::PAIRING, pair_b));
    assert_no_secret_exposure(
        "pair state B debug",
        &format!("{:?}", state_b.legacy),
        &pair_b_secrets,
    );
    state_a.apply_snapshot(&annotate(commands::PAIR_PREVIEW, preview_b));
    let rendered_pair_b = state_a
        .legacy
        .last_pair_preview
        .as_deref()
        .expect("forward last_pair_preview");
    assert!(rendered_pair_b.contains("UI Beta"));
    assert_no_secret_exposure("forward last_pair_preview", rendered_pair_b, &pair_b_secrets);
    assert_no_secret_exposure(
        "pair state A debug",
        &format!("{:?}", state_a.legacy),
        &pair_b_secrets,
    );

    // Reverse pairing preview: A exports -> B previews "UI Alpha".
    let pair_a = execute(dir_a.path(), commands::PAIRING, json!({}))
        .await
        .unwrap();
    let pair_a_code = pair_a["code"].as_str().unwrap().to_owned();
    let pair_a_payload = decode_code_json(&pair_a_code, preview::PAIR_PREFIX);
    let pair_a_token = pair_a_payload["token"].as_str().unwrap().to_owned();
    let pair_a_deposit_key = pair_a_payload["inbox"]["depositKey"]
        .as_str()
        .unwrap()
        .to_owned();
    let pair_a_secrets = [
        pair_a_code.as_str(),
        pair_a_token.as_str(),
        pair_a_deposit_key.as_str(),
    ];

    let local_pair_a = preview::describe(&pair_a_code).expect("local pair preview A");
    assert!(local_pair_a.valid);
    assert_eq!(local_pair_a.kind, Some(preview::CodeKind::Pair));
    assert!(local_pair_a.message.contains("UI Alpha"));
    assert_no_secret_exposure("local pair preview A", &local_pair_a.message, &pair_a_secrets);

    let preview_a = execute(
        dir_b.path(),
        commands::PAIR_PREVIEW,
        json!({ "code": &pair_a_code }),
    )
    .await
    .unwrap();
    assert_eq!(preview_a["name"].as_str(), Some("UI Alpha"));
    for forbidden in ["token", "depositKey", "ownerKey", "key", "password", "code"] {
        assert!(
            preview_a.get(forbidden).is_none(),
            "reverse pair preview exposed field '{forbidden}'"
        );
    }
    assert_no_secret_exposure(
        "backend pair preview A",
        &preview_a.to_string(),
        &pair_a_secrets,
    );

    state_a.apply_snapshot(&annotate(commands::PAIRING, pair_a));
    assert_no_secret_exposure(
        "pair state A debug after export",
        &format!("{:?}", state_a.legacy),
        &pair_a_secrets,
    );
    state_b.apply_snapshot(&annotate(commands::PAIR_PREVIEW, preview_a));
    let rendered_pair_a = state_b
        .legacy
        .last_pair_preview
        .as_deref()
        .expect("reverse last_pair_preview");
    assert!(rendered_pair_a.contains("UI Alpha"));
    assert_no_secret_exposure("reverse last_pair_preview", rendered_pair_a, &pair_a_secrets);
    assert_no_secret_exposure(
        "pair state B debug after reverse preview",
        &format!("{:?}", state_b.legacy),
        &pair_a_secrets,
    );

    // Forward and reverse assistant link previews preserve device names and hide keys.
    for (exporter, previewer, expected_name) in [
        (&dir_a, &dir_b, "UI Alpha"),
        (&dir_b, &dir_a, "UI Beta"),
    ] {
        let link = execute(exporter.path(), commands::ASSISTANT_LINK_EXPORT, json!({}))
            .await
            .unwrap();
        let link_code = link["code"].as_str().unwrap().to_owned();
        let link_payload = decode_code_json(&link_code, preview::ASSISTANT_PREFIX);
        let link_key = link_payload["key"].as_str().unwrap().to_owned();
        let link_secrets = [link_code.as_str(), link_key.as_str()];

        let local_link = preview::describe(&link_code).expect("local link preview");
        assert!(local_link.valid);
        assert_eq!(local_link.kind, Some(preview::CodeKind::AssistantLink));
        assert!(local_link.message.contains(expected_name));
        assert_no_secret_exposure("local link preview", &local_link.message, &link_secrets);

        let link_preview = execute(
            previewer.path(),
            commands::ASSISTANT_LINK_PREVIEW,
            json!({ "code": &link_code }),
        )
        .await
        .unwrap();
        assert_eq!(link_preview["name"].as_str(), Some(expected_name));
        for forbidden in [
            "key",
            "cloud",
            "token",
            "depositKey",
            "ownerKey",
            "password",
            "code",
        ] {
            assert!(
                link_preview.get(forbidden).is_none(),
                "link preview for {expected_name} exposed field '{forbidden}'"
            );
        }
        assert_no_secret_exposure(
            "backend link preview",
            &link_preview.to_string(),
            &link_secrets,
        );

        let mut exporter_state = AppState::default();
        exporter_state.apply_snapshot(&annotate(commands::ASSISTANT_LINK_EXPORT, link));
        assert_no_secret_exposure(
            "link exporter state debug",
            &format!("{:?}", exporter_state.legacy),
            &link_secrets,
        );

        let mut previewer_state = AppState::default();
        previewer_state.apply_snapshot(&annotate(commands::ASSISTANT_LINK_PREVIEW, link_preview));
        let rendered_link = previewer_state
            .legacy
            .last_link_preview
            .as_deref()
            .expect("last_link_preview");
        assert!(rendered_link.contains(expected_name));
        assert_no_secret_exposure("last_link_preview", rendered_link, &link_secrets);
        assert_no_secret_exposure(
            "link previewer state debug",
            &format!("{:?}", previewer_state.legacy),
            &link_secrets,
        );
    }

    shutdown(dir_a.path()).await.unwrap();
    shutdown(dir_b.path()).await.unwrap();
}

#[cfg(feature = "ui")]
mod offscreen {
    use cpui::accesskit::{Action, ActionRequest, Role, TreeId};
    use cpui::{App, Context, Offscreen, Theme, Ui};
    use mpt_transfer_ui::commands;
    use mpt_transfer_ui::ui::Page;
    use serde_json::{Value, json};

    struct Host {
        page: Page,
        snapshot: Value,
        emitted: Vec<(String, Value)>,
    }

    impl App for Host {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.emitted.push(cmd);
            }
        }
    }

    fn click_button(ctx: &mut Context, target: &mut Offscreen, host: &mut Host, label: &str) {
        let tree = ctx.accessibility();
        let (node_id, _) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
            .unwrap_or_else(|| panic!("expected button '{label}'"));
        assert!(ctx.accessibility_action(ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: *node_id,
            data: None,
        }));
        ctx.frame(target, host);
    }

    #[test]
    fn initial_empty_snapshot_emits_single_read_only_inspect_and_renders() {
        let mut target = Offscreen::new(960.0, 680.0, 1.0).expect("offscreen target");
        let mut ctx = Context::new(Theme::light());
        let mut host = Host {
            page: Page::new(),
            snapshot: json!({}),
            emitted: Vec::new(),
        };
        let out = ctx.frame(&mut target, &mut host);
        assert!(out.drawn);
        assert_eq!(target.snapshot().width, 960);
        assert_eq!(target.snapshot().height, 680);
        assert_eq!(
            host.emitted,
            vec![(commands::ASSISTANT_INSPECT.to_owned(), json!({}))]
        );

        // Second frame with unchanged empty snapshot must not re-emit commands.
        ctx.frame(&mut target, &mut host);
        assert_eq!(host.emitted.len(), 1);
    }

    #[test]
    fn initial_legacy_inspect_chains_assistant_inspect() {
        let mut target = Offscreen::new(960.0, 680.0, 1.0).expect("offscreen target");
        let mut ctx = Context::new(Theme::light());
        let mut host = Host {
            page: Page::new(),
            snapshot: json!({
                "_command": commands::INSPECT,
                "_busy": false,
                "localDeviceId": "pc-1",
                "settings": { "receiveDirectory": "C:/tmp", "maxReceiveGiB": 20 },
                "peers": [],
                "receiving": true,
            }),
            emitted: Vec::new(),
        };
        ctx.frame(&mut target, &mut host);
        assert_eq!(
            host.emitted,
            vec![(commands::ASSISTANT_INSPECT.to_owned(), json!({}))]
        );
    }

    #[test]
    fn renders_wide_and_narrow_conversation_with_honest_states_and_actions() {
        let snapshot = json!({
            "_command": commands::ASSISTANT_INSPECT,
            "identity": {
                "id": "desktop-1",
                "name": "Desktop",
                "linked": true,
                "conversationKey": "shared:s1",
                "publicRoomState": "private"
            },
            "items": [
                {
                    "id": "item-stored",
                    "kind": "file",
                    "name": "deck.pdf",
                    "size": 4096,
                    "createdAt": "2026-12-26T10:00:00Z",
                    "senderDeviceId": "desktop-1",
                    "senderName": "Desktop",
                    "state": "stored",
                    "transportRoute": "cloud-quark",
                    "receipts": []
                },
                {
                    "id": "item-delivered",
                    "kind": "text",
                    "text": "已送达文本",
                    "createdAt": "2026-12-26T10:01:00Z",
                    "senderDeviceId": "desktop-1",
                    "senderName": "Desktop",
                    "state": "delivered",
                    "receipts": [{
                        "itemId": "item-delivered",
                        "deviceId": "phone-1",
                        "deviceName": "Pixel",
                        "savedAt": "2026-12-26T10:01:05Z",
                        "bytes": 0
                    }]
                }
            ],
            "pendingRequests": [{
                "requestId": "req-1",
                "deviceId": "phone-2",
                "name": "Phone",
                "itemNames": ["photo.png"],
                "expiresAt": "2026-12-26T11:00:00Z"
            }],
            "relay": { "state": "available", "message": "" },
            "receiving": true
        });

        let mut wide = Offscreen::new(960.0, 680.0, 1.0).expect("wide offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut host = Host {
            page: Page::new(),
            snapshot: snapshot.clone(),
            emitted: Vec::new(),
        };
        let out = ctx.frame(&mut wide, &mut host);
        assert!(out.drawn);
        assert!(host.emitted.is_empty());

        let first_pixel = wide.snapshot().pixels[0];
        assert!(wide.snapshot().pixels.iter().any(|&p| p != first_pixel));

        // Clicking Sync emits file-transfer.assistant.sync.
        click_button(&mut ctx, &mut wide, &mut host, "同步");
        assert_eq!(
            host.emitted.last(),
            Some(&(commands::ASSISTANT_SYNC.to_owned(), json!({})))
        );

        // Clicking WebDrop emits file-transfer.drop.list.
        click_button(&mut ctx, &mut wide, &mut host, "直下");
        assert_eq!(
            host.emitted.last(),
            Some(&(commands::DROP_LIST.to_owned(), json!({})))
        );

        // Clicking Cloud opens the sheet and emits cloud.accounts.inspect.
        click_button(&mut ctx, &mut wide, &mut host, "关闭");
        click_button(&mut ctx, &mut wide, &mut host, "网盘");
        assert_eq!(
            host.emitted.last(),
            Some(&(commands::CLOUD_ACCOUNTS_INSPECT.to_owned(), json!({})))
        );

        // Narrow mobile-width render also succeeds cleanly.
        let mut narrow = Offscreen::new(420.0, 720.0, 1.0).expect("narrow offscreen");
        let mut narrow_ctx = Context::new(Theme::dark());
        let mut narrow_host = Host {
            page: Page::new(),
            snapshot,
            emitted: Vec::new(),
        };
        let narrow_out = narrow_ctx.frame(&mut narrow, &mut narrow_host);
        assert!(narrow_out.drawn);
        assert!(narrow_host.emitted.is_empty());
    }

    fn assert_pair_preview_accessible(
        ctx: &mut Context,
        expected: &str,
        absent: Option<&str>,
        secrets: &[&str],
    ) {
        let tree = ctx.accessibility();
        assert!(
            tree.nodes
                .iter()
                .any(|(_, node)| node.value().is_some_and(|v| v.contains(expected))),
            "expected accessibility text containing '{expected}'"
        );
        if let Some(forbidden_text) = absent {
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|(_, node)| node.value().is_some_and(|v| v.contains(forbidden_text))),
                "unexpected stale accessibility text containing '{forbidden_text}'"
            );
        }
        for (_, node) in &tree.nodes {
            let rendered = format!("{node:?}");
            for secret in secrets {
                assert!(
                    !rendered.contains(secret),
                    "secret material leaked into accessibility tree"
                );
            }
        }
    }

    #[test]
    fn pair_preview_tracks_forward_reverse_events_without_exposing_keys() {
        let mut target = Offscreen::new(960.0, 680.0, 1.0).expect("offscreen target");
        let mut ctx = Context::new(Theme::light());
        let mut host = Host {
            page: Page::new(),
            snapshot: json!({}),
            emitted: Vec::new(),
        };
        ctx.frame(&mut target, &mut host);
        assert_eq!(
            host.emitted,
            vec![(commands::ASSISTANT_INSPECT.to_owned(), json!({}))]
        );
        host.emitted.clear();

        click_button(&mut ctx, &mut target, &mut host, "添加设备");

        let beta_token = "SECRET_BETA_TOKEN_0123456789";
        let beta_deposit = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let forward = json!({
            "_command": commands::PAIR_PREVIEW,
            "_busy": false,
            "deviceId": "beta-1",
            "name": "UI Beta",
            "address": "127.0.0.1",
            "hasInbox": true,
            "inboxId": "inbox-beta",
            "token": beta_token,
            "depositKey": beta_deposit,
        });
        host.snapshot = forward.clone();
        ctx.frame(&mut target, &mut host);
        assert_pair_preview_accessible(
            &mut ctx,
            "已识别：UI Beta",
            None,
            &[beta_token, beta_deposit],
        );

        // Event-only update must keep the rendered preview intact and emit one refresh.
        let mut with_event = forward;
        with_event["_event"] = json!({
            "seq": 1,
            "type": "file-transfer.assistant.changed",
            "payload": { "reason": "receive.request" },
        });
        host.snapshot = with_event;
        host.emitted.clear();
        ctx.frame(&mut target, &mut host);
        assert_eq!(
            host.emitted,
            vec![(commands::ASSISTANT_INSPECT.to_owned(), json!({}))]
        );
        assert_pair_preview_accessible(
            &mut ctx,
            "已识别：UI Beta",
            None,
            &[beta_token, beta_deposit],
        );

        // Applying the refreshed assistant inspect must not wipe the open pair preview.
        host.snapshot = json!({
            "_command": commands::ASSISTANT_INSPECT,
            "_busy": false,
            "identity": {
                "id": "alpha-1",
                "name": "UI Alpha",
                "linked": false,
                "conversationKey": "shared:s1",
                "publicRoomState": "private",
            },
            "items": [],
            "pendingRequests": [],
            "relay": { "state": "available", "message": "" },
            "receiving": false,
        });
        host.emitted.clear();
        ctx.frame(&mut target, &mut host);
        assert!(host.emitted.is_empty());
        assert_pair_preview_accessible(
            &mut ctx,
            "已识别：UI Beta",
            None,
            &[beta_token, beta_deposit],
        );

        // Reverse pair preview replaces the displayed device name without exposing keys.
        let alpha_token = "SECRET_ALPHA_TOKEN_0123456789";
        let alpha_deposit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        host.snapshot = json!({
            "_command": commands::PAIR_PREVIEW,
            "_busy": false,
            "deviceId": "alpha-1",
            "name": "UI Alpha",
            "address": "127.0.0.1",
            "hasInbox": true,
            "inboxId": "inbox-alpha",
            "token": alpha_token,
            "depositKey": alpha_deposit,
        });
        ctx.frame(&mut target, &mut host);
        assert_pair_preview_accessible(
            &mut ctx,
            "已识别：UI Alpha",
            Some("已识别：UI Beta"),
            &[beta_token, beta_deposit, alpha_token, alpha_deposit],
        );
    }
}
