//! Focused offline tests for credential persistence boundaries and cleanup across
//! `file-transfer.cloud.accounts.authorize.begin` and `authorize.cancel`, plus
//! failed re-login compatibility preserving existing settings and secrets.
//!
//! Uses only isolated temporary directories and `MemorySecretStore` via public APIs:
//! no OS vault, no network listeners or outbound calls, no live accounts, and no
//! external authorization.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use url::Url;

use mpt_transfer_cloud::models::{CloudAccount, CloudAccountState, CloudPreferences};
use mpt_transfer_cloud::redact::{new_hex_key, new_id_hex_32};
use mpt_transfer_cloud::secrets::{MODULE_ID, MemorySecretStore, SecretStore};
use mpt_transfer_cloud::stores::{CloudAccountStore, read_preferences};
use mpt_transfer_cloud::{
    CloudContext, RuntimeOverrides, execute, register_context, remove_context,
};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let id = new_id_hex_32().unwrap();
        let path = std::env::temp_dir().join(format!("mpt-c06-vault-{label}-{id}"));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        remove_context(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn setup_context(
    root: &TempRoot,
    secrets: Arc<MemorySecretStore>,
    openlist_executable: Option<PathBuf>,
) -> Arc<CloudContext> {
    register_context(
        root.path(),
        RuntimeOverrides {
            public_relay_base_url: Some(Url::parse("http://127.0.0.1:1/").unwrap()),
            openlist_executable,
            secret_store: Some(secrets),
            device_name: Some("Vault Roundtrip Fixture".to_string()),
            receiving_enabled: Some(false),
            ..Default::default()
        },
    )
}

async fn seed_existing_settings(
    root: &Path,
    secrets: &MemorySecretStore,
    account_id: &str,
) -> (String, String) {
    let prefs_path = root.join("preferences.json");
    let prefs = json!({
        "deviceId": "vault-fixture-device",
        "listenAddress": "127.0.0.1",
        "webDavUrl": "http://127.0.0.1:1/dav/",
        "username": "existing-user",
        "recipient": "android",
        "peers": [{
            "deviceId": "peer-keep-1",
            "name": "Existing Peer",
            "address": "100.64.0.9"
        }]
    });
    std::fs::write(&prefs_path, serde_json::to_vec_pretty(&prefs).unwrap()).unwrap();

    let account = CloudAccount {
        id: account_id.to_string(),
        provider_id: "quark".to_string(),
        display_name: "Existing Quark".to_string(),
        status: "ready".to_string(),
        folder_id: "/mpt-account-existing/MPT-existing".to_string(),
        folder_name: "MPT-existing".to_string(),
        storage_id: 7,
        mount_path: "/mpt-account-existing".to_string(),
        capacity: Some(1024),
        error: None,
        recovery: None,
    };
    let state = CloudAccountState {
        accounts: vec![account],
        preferences: CloudPreferences {
            default_account_id: Some(account_id.to_string()),
            mode: "auto".to_string(),
            ..Default::default()
        },
    };
    CloudAccountStore::new(root.join("cloud-accounts.json"))
        .save(&state)
        .await
        .unwrap();

    secrets
        .save(MODULE_ID, "password", "existing-webdav-password")
        .unwrap();
    secrets
        .save(
            MODULE_ID,
            &format!("cloud-account-{account_id}"),
            "existing-provider-cookie",
        )
        .unwrap();
    secrets
        .save(MODULE_ID, "conversation-id", "vault-private-conv")
        .unwrap();
    secrets
        .save(MODULE_ID, "conversation-key", &new_hex_key().unwrap())
        .unwrap();
    secrets
        .save(MODULE_ID, "conversation-linked", "imported")
        .unwrap();

    (
        std::fs::read_to_string(&prefs_path).unwrap(),
        std::fs::read_to_string(root.join("cloud-accounts.json")).unwrap(),
    )
}

fn drain_events(
    rx: &mut tokio::sync::broadcast::Receiver<mpt_transfer_cloud::models::ModuleEvent>,
) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push((event.event_type, event.payload));
    }
    events
}

fn write_non_executable_openlist_fixture(root: &Path) -> PathBuf {
    let path = root.join("openlist-disabled-fixture");
    std::fs::write(&path, b"disabled-openlist-fixture\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    path
}

#[tokio::test]
async fn authorize_begin_and_cancel_keep_vault_and_disk_untouched() {
    let root = TempRoot::new("begin-cancel");
    let secrets = MemorySecretStore::new();
    let ctx = setup_context(&root, secrets.clone(), None);
    let mut events_rx = ctx.subscribe_events();

    // Default (native authorization unavailable) creates a blocked operation with no URL.
    let blocked = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({ "providerId": "quark" }),
    )
    .await
    .unwrap();
    let blocked_id = blocked["operationId"].as_str().unwrap().to_string();
    assert!(!blocked_id.is_empty());
    assert_eq!(blocked["providerId"], "quark");
    assert!(blocked["accountId"].is_null());
    assert_eq!(blocked["state"], "blocked");
    assert!(blocked["authorizationUrl"].is_null());
    assert!(blocked["error"].is_string());
    assert!(blocked["recovery"].is_string());
    assert!(secrets.snapshot().is_empty());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

    // Completing a blocked operation fails without persisting or leaking the credential.
    let blocked_sentinel = "SENTINEL_BLOCKED_QUARK_COOKIE";
    let blocked_err = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": blocked_id,
            "credential": blocked_sentinel,
            "credentialKind": "cookie"
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!blocked_err.contains(blocked_sentinel));
    let blocked_status = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.status",
        json!({ "operationId": blocked_id }),
    )
    .await
    .unwrap();
    assert_eq!(blocked_status["state"], "blocked");
    assert!(blocked_status["authorizationUrl"].is_null());

    // Begin two independent waiting operations; cancelling one must not disturb the other.
    let baidu = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({
            "providerId": "baidu",
            "nativeAuthorizationAvailable": true
        }),
    )
    .await
    .unwrap();
    let baidu_id = baidu["operationId"].as_str().unwrap().to_string();
    assert_eq!(baidu["providerId"], "baidu");
    assert_eq!(baidu["state"], "waiting");
    assert_eq!(baidu["authorizationUrl"], "https://api.oplist.org/");
    assert!(baidu["error"].is_null());
    assert!(baidu["recovery"].is_string());

    let quark = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({
            "providerId": "quark",
            "nativeAuthorizationAvailable": true
        }),
    )
    .await
    .unwrap();
    let quark_id = quark["operationId"].as_str().unwrap().to_string();
    assert_eq!(quark["providerId"], "quark");
    assert_eq!(quark["state"], "waiting");
    assert_eq!(quark["authorizationUrl"], "https://pan.quark.cn/");
    assert!(quark["error"].is_null());

    // Cancel baidu operation: clears authorizationUrl and transitions to cancelled.
    let cancelled = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.cancel",
        json!({ "operationId": baidu_id }),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["operationId"], baidu_id);
    assert_eq!(cancelled["state"], "cancelled");
    assert!(cancelled["authorizationUrl"].is_null());

    // Cancelling again is idempotent.
    let cancelled_again = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.cancel",
        json!({ "operationId": baidu_id }),
    )
    .await
    .unwrap();
    assert_eq!(cancelled_again["state"], "cancelled");
    assert!(cancelled_again["authorizationUrl"].is_null());

    // Completing the cancelled operation fails and never leaks or persists credentials.
    let cancel_sentinel = "SENTINEL_CANCELLED_REFRESH_TOKEN";
    let cancel_err = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": baidu_id,
            "credential": cancel_sentinel,
            "credentialKind": "refreshToken"
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!cancel_err.contains(cancel_sentinel));

    let baidu_status = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.status",
        json!({ "operationId": baidu_id }),
    )
    .await
    .unwrap();
    assert_eq!(baidu_status["state"], "cancelled");
    assert!(baidu_status["authorizationUrl"].is_null());

    // Sibling waiting operation remains waiting until explicitly cancelled.
    let quark_status = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.status",
        json!({ "operationId": quark_id }),
    )
    .await
    .unwrap();
    assert_eq!(quark_status["state"], "waiting");
    assert_eq!(quark_status["authorizationUrl"], "https://pan.quark.cn/");

    let quark_cancelled = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.cancel",
        json!({ "operationId": quark_id }),
    )
    .await
    .unwrap();
    assert_eq!(quark_cancelled["state"], "cancelled");
    assert!(quark_cancelled["authorizationUrl"].is_null());

    let blocked_cancelled = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.cancel",
        json!({ "operationId": blocked_id }),
    )
    .await
    .unwrap();
    assert_eq!(blocked_cancelled["state"], "cancelled");
    assert!(blocked_cancelled["authorizationUrl"].is_null());

    // Inspect reports no persisted accounts, cleared URLs, and no leaked credentials.
    let inspect = execute(
        root.path(),
        "file-transfer.cloud.accounts.inspect",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(inspect["accounts"].as_array().unwrap().len(), 0);
    let inspect_text = inspect.to_string();
    assert!(!inspect_text.contains(blocked_sentinel));
    assert!(!inspect_text.contains(cancel_sentinel));
    let ops = inspect["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 3);
    assert!(
        ops.iter()
            .all(|op| op["state"] == "cancelled" && op["authorizationUrl"].is_null())
    );

    // No secrets, no disk state files, and no leaked event payloads.
    assert!(secrets.snapshot().is_empty());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    assert!(
        ctx.state
            .lock()
            .unwrap()
            .cloud_preparation_cancels
            .is_empty()
    );

    let events = drain_events(&mut events_rx);
    assert!(
        events
            .iter()
            .any(|(kind, payload)| kind == "file-transfer.cloud.accounts.changed"
                && payload["reason"] == "authorization")
    );
    assert!(
        events
            .iter()
            .any(|(kind, payload)| kind == "file-transfer.cloud.accounts.changed"
                && payload["reason"] == "cancelled")
    );
    for (_, payload) in events {
        let text = payload.to_string();
        assert!(!text.contains(blocked_sentinel));
        assert!(!text.contains(cancel_sentinel));
    }
}

#[tokio::test]
async fn authorize_begin_validation_and_cancel_unknown_preserve_existing_state() {
    let root = TempRoot::new("begin-validate");
    let secrets = MemorySecretStore::new();
    let account_id = "acc-existing-1";
    let (before_prefs, before_accounts) =
        seed_existing_settings(root.path(), &secrets, account_id).await;
    let before_secrets = secrets.snapshot();
    let _ctx = setup_context(&root, secrets.clone(), None);

    assert!(
        execute(
            root.path(),
            "file-transfer.cloud.accounts.authorize.begin",
            json!({}),
        )
        .await
        .is_err()
    );
    assert!(
        execute(
            root.path(),
            "file-transfer.cloud.accounts.authorize.begin",
            json!({ "providerId": "unsupported" }),
        )
        .await
        .is_err()
    );
    assert!(
        execute(
            root.path(),
            "file-transfer.cloud.accounts.authorize.begin",
            json!({ "providerId": "quark", "accountId": "missing-account" }),
        )
        .await
        .is_err()
    );
    assert!(
        execute(
            root.path(),
            "file-transfer.cloud.accounts.authorize.begin",
            json!({ "providerId": "baidu", "accountId": account_id }),
        )
        .await
        .is_err()
    );
    assert!(
        execute(
            root.path(),
            "file-transfer.cloud.accounts.authorize.cancel",
            json!({}),
        )
        .await
        .is_err()
    );
    assert!(
        execute(
            root.path(),
            "file-transfer.cloud.accounts.authorize.cancel",
            json!({ "operationId": "0123456789abcdef0123456789abcdef" }),
        )
        .await
        .is_err()
    );
    assert!(
        execute(
            root.path(),
            "file-transfer.cloud.accounts.authorize.status",
            json!({ "operationId": "0123456789abcdef0123456789abcdef" }),
        )
        .await
        .is_err()
    );

    // Matching relogin begin + cancel must preserve the existing account and credentials.
    let relogin = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({
            "providerId": "quark",
            "accountId": account_id,
            "nativeAuthorizationAvailable": true
        }),
    )
    .await
    .unwrap();
    let op_id = relogin["operationId"].as_str().unwrap();
    assert_eq!(relogin["accountId"], account_id);
    assert_eq!(relogin["state"], "waiting");

    let cancelled = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.cancel",
        json!({ "operationId": op_id }),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["accountId"], account_id);
    assert_eq!(cancelled["state"], "cancelled");
    assert!(cancelled["authorizationUrl"].is_null());

    assert_eq!(secrets.snapshot(), before_secrets);
    assert_eq!(
        std::fs::read_to_string(root.path().join("preferences.json")).unwrap(),
        before_prefs
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("cloud-accounts.json")).unwrap(),
        before_accounts
    );

    let inspect = execute(
        root.path(),
        "file-transfer.cloud.accounts.inspect",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(inspect["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(inspect["accounts"][0]["id"], account_id);
    assert_eq!(inspect["accounts"][0]["status"], "ready");
    assert_eq!(inspect["preferences"]["defaultAccountId"], account_id);
}

#[tokio::test]
async fn invalid_authorize_complete_keeps_waiting_state_until_cancel() {
    let root = TempRoot::new("invalid-complete");
    let secrets = MemorySecretStore::new();
    let account_id = "acc-existing-2";
    let (before_prefs, before_accounts) =
        seed_existing_settings(root.path(), &secrets, account_id).await;
    let before_secrets = secrets.snapshot();
    let _ctx = setup_context(&root, secrets.clone(), None);

    let baidu = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({
            "providerId": "baidu",
            "nativeAuthorizationAvailable": true
        }),
    )
    .await
    .unwrap();
    let baidu_id = baidu["operationId"].as_str().unwrap();

    let bad_kind_sentinel = "SENTINEL_BAD_KIND_BAIDU";
    let err = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": baidu_id,
            "credential": bad_kind_sentinel,
            "credentialKind": "cookie"
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!err.contains(bad_kind_sentinel));

    let ctrl_sentinel = "SENTINEL_CTRL_BAIDU\nLINE2";
    let err = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": baidu_id,
            "credential": ctrl_sentinel,
            "credentialKind": "refreshToken"
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!err.contains("SENTINEL_CTRL_BAIDU"));

    let oversize = "Z".repeat(32769);
    let err = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": baidu_id,
            "credential": oversize,
            "credentialKind": "refreshToken"
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!err.contains("ZZZZ"));

    // Operation remains waiting after validation failures and cancels cleanly afterwards.
    let status = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.status",
        json!({ "operationId": baidu_id }),
    )
    .await
    .unwrap();
    assert_eq!(status["state"], "waiting");
    assert_eq!(status["authorizationUrl"], "https://api.oplist.org/");

    let cancelled = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.cancel",
        json!({ "operationId": baidu_id }),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["state"], "cancelled");
    assert!(cancelled["authorizationUrl"].is_null());

    // Wrong kind is also rejected for quark without modifying state.
    let quark = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({
            "providerId": "quark",
            "nativeAuthorizationAvailable": true
        }),
    )
    .await
    .unwrap();
    let quark_id = quark["operationId"].as_str().unwrap();
    let quark_sentinel = "SENTINEL_BAD_KIND_QUARK";
    let err = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": quark_id,
            "credential": quark_sentinel,
            "credentialKind": "refreshToken"
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!err.contains(quark_sentinel));
    let quark_cancelled = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.cancel",
        json!({ "operationId": quark_id }),
    )
    .await
    .unwrap();
    assert_eq!(quark_cancelled["state"], "cancelled");
    assert!(quark_cancelled["authorizationUrl"].is_null());

    assert_eq!(secrets.snapshot(), before_secrets);
    assert_eq!(
        std::fs::read_to_string(root.path().join("preferences.json")).unwrap(),
        before_prefs
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("cloud-accounts.json")).unwrap(),
        before_accounts
    );
}

#[tokio::test]
async fn failed_relogin_preserves_existing_settings_account_and_secrets() {
    let root = TempRoot::new("failed-relogin");
    let secrets = MemorySecretStore::new();
    let account_id = "acc-existing-3";
    let (before_prefs, before_accounts) =
        seed_existing_settings(root.path(), &secrets, account_id).await;
    let before_secrets = secrets.snapshot();
    // Point OpenList at a local non-executable fixture so complete fails offline
    // inside the authorization preparation path without downloading or spawning.
    let disabled_openlist = write_non_executable_openlist_fixture(root.path());
    let ctx = setup_context(&root, secrets.clone(), Some(disabled_openlist));
    let mut events_rx = ctx.subscribe_events();

    let relogin = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({
            "providerId": "quark",
            "accountId": account_id,
            "nativeAuthorizationAvailable": true
        }),
    )
    .await
    .unwrap();
    let op_id = relogin["operationId"].as_str().unwrap().to_string();
    assert_eq!(relogin["state"], "waiting");

    let failed_sentinel = "SENTINEL_FAILED_LOGIN_COOKIE";
    let completed = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": op_id,
            "credential": failed_sentinel,
            "credentialKind": "cookie"
        }),
    )
    .await
    .unwrap();
    assert_eq!(completed["operationId"], op_id);
    assert_eq!(completed["accountId"], account_id);
    assert_eq!(completed["state"], "failed");
    assert!(completed["authorizationUrl"].is_null());
    assert!(completed["error"].is_string());
    assert!(completed["recovery"].is_string());
    assert!(!completed.to_string().contains(failed_sentinel));

    // Preparation cancellation handle must be cleaned up on failure.
    assert!(
        ctx.state
            .lock()
            .unwrap()
            .cloud_preparation_cancels
            .is_empty()
    );

    // A failed operation cannot be completed again.
    let replay_sentinel = "SENTINEL_REPLAY_AFTER_FAIL";
    let replay_err = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": op_id,
            "credential": replay_sentinel,
            "credentialKind": "cookie"
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!replay_err.contains(replay_sentinel));

    let status = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.status",
        json!({ "operationId": op_id }),
    )
    .await
    .unwrap();
    assert_eq!(status["state"], "failed");
    assert!(status["authorizationUrl"].is_null());

    // Existing vault entries (including provider cookie and WebDAV password),
    // preferences.json, and cloud-accounts.json must remain completely intact.
    assert_eq!(secrets.snapshot(), before_secrets);
    assert!(secrets.read(MODULE_ID, "openlist-admin").unwrap().is_none());
    assert_eq!(
        secrets
            .read(MODULE_ID, &format!("cloud-account-{account_id}"))
            .unwrap()
            .as_deref(),
        Some("existing-provider-cookie")
    );
    assert_eq!(
        secrets.read(MODULE_ID, "password").unwrap().as_deref(),
        Some("existing-webdav-password")
    );

    assert_eq!(
        std::fs::read_to_string(root.path().join("preferences.json")).unwrap(),
        before_prefs
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("cloud-accounts.json")).unwrap(),
        before_accounts
    );
    let parsed_prefs = read_preferences(&root.path().join("preferences.json"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parsed_prefs["webDavUrl"], "http://127.0.0.1:1/dav/");
    assert_eq!(parsed_prefs["username"], "existing-user");
    assert_eq!(parsed_prefs["deviceId"], "vault-fixture-device");
    assert_eq!(parsed_prefs["peers"].as_array().unwrap().len(), 1);

    let parsed_accounts = CloudAccountStore::new(root.path().join("cloud-accounts.json"))
        .load()
        .await
        .unwrap();
    assert_eq!(parsed_accounts.accounts.len(), 1);
    assert_eq!(parsed_accounts.accounts[0].id, account_id);
    assert_eq!(parsed_accounts.accounts[0].status, "ready");
    assert_eq!(
        parsed_accounts.preferences.default_account_id.as_deref(),
        Some(account_id)
    );

    let inspect = execute(
        root.path(),
        "file-transfer.cloud.accounts.inspect",
        json!({}),
    )
    .await
    .unwrap();
    let inspect_text = inspect.to_string();
    assert!(!inspect_text.contains(failed_sentinel));
    assert!(!inspect_text.contains(replay_sentinel));
    assert!(!inspect_text.contains("existing-provider-cookie"));
    assert!(!inspect_text.contains("existing-webdav-password"));

    for (_, payload) in drain_events(&mut events_rx) {
        let text = payload.to_string();
        assert!(!text.contains(failed_sentinel));
        assert!(!text.contains(replay_sentinel));
        assert!(!text.contains("existing-provider-cookie"));
        assert!(!text.contains("existing-webdav-password"));
    }
}
