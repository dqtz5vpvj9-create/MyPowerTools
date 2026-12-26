//! Deterministic offline fixture tests for `mpt-transfer-cloud`.
//!
//! Every HTTP test binds an isolated loopback listener on `127.0.0.1:0` and uses
//! `MemorySecretStore` + a unique temporary `MPT_DATA_ROOT`. Zero live network access,
//! zero OS credential store mutation, and zero external side effects.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use url::Url;

use mpt_transfer_cloud::models::{
    AssistantItemKind, AssistantManifest, CloudAccount, CloudAccountState, CloudAttachmentOffer,
    CloudConnection, CloudFile, CloudPayloadMapping, CloudPayloadRequest, LinkCodePayload,
    Pairing, PublicInboxIdentity, PublicInboxPairing, QuarkShareDescriptor, RelayAccount,
    SharedLocator, pause_cloud_account_pure, set_cloud_mode, set_default_cloud_account,
};
use mpt_transfer_cloud::openlist_accounts::{OpenListCloudAccountClient, provider_addition};
use mpt_transfer_cloud::openlist_runtime::{
    OpenListArch, OpenListDesktopPlatform, OpenListRuntime, OpenListRuntimeOrigin,
    describe_target, layout_executable, mapped_path, native_library_dir_from_maps,
    packaged_executable, parse_generated_admin_password, require_android_executable,
    select_android_executable, select_desktop_executable,
};
use mpt_transfer_cloud::openlist_setup::{
    RELAY_ACCOUNT_PERMISSION, connect_relay_account, extract_base_path, match_saved_account,
};
use mpt_transfer_cloud::public_inbox::{
    PublicInboxClient, PublicInboxError, PublicInboxErrorKind, PublicInboxRetryPolicy,
};
use mpt_transfer_cloud::public_relay::{
    CHANGES_PATH, CONVERSATIONS_PATH, CloudRelayClient, DAV_PATH, PUBLIC_ROOM_AUTH_PATH,
    PublicRelayClient, SharedLocatorClient, SharedLocatorTransfer, SharedRelayRoute,
};
use mpt_transfer_cloud::quark_share::QuarkShareClient;
use mpt_transfer_cloud::redact::{
    new_hex_key, new_id_hex_32, new_item_id, percent_decode_strict, percent_encode_strict,
    redact_secrets,
};
use mpt_transfer_cloud::secrets::{MODULE_ID, MemorySecretStore, SecretStore};
use mpt_transfer_cloud::stores::{
    AssistantStore, CloudAccountStore, CloudPayloadStore, PublishQueue, TransferStore,
    read_preferences, read_relay_account,
};
use mpt_transfer_cloud::validation::{
    validate_file_name, validate_mount_path, validate_webdav_url,
};
use mpt_transfer_cloud::webdav::OpenListClient;
use mpt_transfer_cloud::xml::parse_multistatus;
use mpt_transfer_cloud::{
    HANDLED_COMMANDS, RuntimeOverrides, execute, handles_command, register_context, remove_context,
    run,
};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let id = new_id_hex_32().unwrap();
        let path = std::env::temp_dir().join(format!("mpt-c06-{label}-{id}"));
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

// ---- Minimal async HTTP/1.1 test server --------------------------------------------------------

struct HttpReq {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct HttpResp {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResp {
    fn ok_bytes(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body,
        }
    }

    fn json(status: u16, reason: &'static str, value: &Value) -> Self {
        Self {
            status,
            reason,
            headers: vec![("Content-Type".into(), "application/json; charset=utf-8".into())],
            body: serde_json::to_vec(value).unwrap(),
        }
    }

    fn status(status: u16, reason: &'static str) -> Self {
        Self {
            status,
            reason,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    fn xml(body: String) -> Self {
        Self {
            status: 207,
            reason: "Multi-Status",
            headers: vec![("Content-Type".into(), "application/xml; charset=utf-8".into())],
            body: body.into_bytes(),
        }
    }
}

struct MockServer {
    base_url: Url,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(HttpReq) -> HttpResp + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let h = Arc::clone(&handler);
                        tokio::spawn(async move {
                            let _ = handle_conn(stream, h).await;
                        });
                    }
                }
            }
        });
        Self {
            base_url,
            shutdown,
            task,
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.task.abort();
    }
}

async fn handle_conn<F>(mut stream: TcpStream, handler: Arc<F>) -> std::io::Result<()>
where
    F: Fn(HttpReq) -> HttpResp + Send + Sync + 'static,
{
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subseq(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_target = parts.next().unwrap_or("/");
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_target.to_string(), String::new()),
    };
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim().to_string();
            if kl == "content-length" {
                content_length = vt.parse().unwrap_or(0);
            } else if kl == "transfer-encoding" && vt.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
            headers.insert(kl, vt);
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    if is_chunked {
        body = read_chunked_body(&mut stream, body).await?;
    } else {
        while body.len() < content_length {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_length);
    }

    let resp = handler(HttpReq {
        method,
        path,
        query,
        headers,
        body,
    });
    let mut out = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.reason,
        resp.body.len()
    );
    for (k, v) in resp.headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    stream.write_all(out.as_bytes()).await?;
    if !resp.body.is_empty() {
        stream.write_all(&resp.body).await?;
    }
    stream.flush().await
}

async fn read_chunked_body(stream: &mut TcpStream, mut buf: Vec<u8>) -> std::io::Result<Vec<u8>> {
    let mut decoded = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        while find_subseq(&buf, b"\r\n").is_none() {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Ok(decoded);
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let line_end = find_subseq(&buf, b"\r\n").unwrap();
        let line = String::from_utf8_lossy(&buf[..line_end]).to_string();
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("0").trim(), 16)
            .unwrap_or(0);
        buf.drain(0..line_end + 2);
        if size == 0 {
            break;
        }
        while buf.len() < size + 2 {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        decoded.extend_from_slice(&buf[..size.min(buf.len())]);
        let drain_len = (size + 2).min(buf.len());
        buf.drain(0..drain_len);
    }
    Ok(decoded)
}

fn find_subseq(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---- Core & validation tests ------------------------------------------------------------------

#[test]
fn validation_xml_and_redaction_parity() {
    assert!(validate_webdav_url("https://cloud.example.com/dav").is_ok());
    assert!(validate_webdav_url("http://100.64.0.10:15244/dav").is_ok());
    assert!(validate_webdav_url("http://127.0.0.1:15244/dav").is_ok());
    assert!(validate_webdav_url("http://mpt-relay.tail.lixinrui000.cn/mpt/relay/dav/").is_ok());
    assert!(validate_webdav_url("http://example.com/dav").is_err());
    assert!(validate_webdav_url("http://mpt-relay.tail.lixinrui000.cn.evil.test/dav").is_err());
    assert!(validate_webdav_url("https://user:pass@cloud.example.com/dav").is_err());
    assert!(validate_webdav_url("https://cloud.example.com/dav?x=1").is_err());

    assert!(validate_file_name("报告-v2.pdf").is_ok());
    assert!(validate_file_name("CON.txt").is_err());
    assert!(validate_file_name("../escape").is_err());
    assert!(validate_file_name("trailing ").is_err());

    assert!(validate_mount_path("/mount", "/mount/sub").is_ok());
    assert!(validate_mount_path("/mount", "/mount2").is_err());
    assert!(validate_mount_path("/mount", "/mount/../other").is_err());
    assert!(validate_mount_path("/mount", "/mount/\\outside").is_err());

    let encoded = percent_encode_strict("报告-δ✅ v2(最终).pdf");
    assert_eq!(percent_decode_strict(&encoded).unwrap(), "报告-δ✅ v2(最终).pdf");
    assert!(percent_decode_strict("%ZZ").is_err());

    let redacted = redact_secrets(
        r#"{"password":"topsecret","cookie":"abc=123"} adminPassword=super mpt://cloud/YWJj"#,
    );
    assert!(!redacted.contains("topsecret"));
    assert!(!redacted.contains("abc=123"));
    assert!(!redacted.contains("super"));
    assert!(!redacted.contains("YWJj"));
    assert!(redacted.contains("mpt://connection/****"));

    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
    <d:multistatus xmlns:d="DAV:">
      <d:response>
        <d:href>/dav/assistant/conv/0123456789abcdef0123456789abcdef/</d:href>
        <d:propstat><d:prop>
          <d:getlastmodified>Mon, 01 Jan 2026 00:00:00 GMT</d:getlastmodified>
          <d:getcontentlength>42</d:getcontentlength>
          <d:resourcetype><d:collection/></d:resourcetype>
        </d:prop></d:propstat>
      </d:response>
      <d:response>
        <d:href>/dav/a&amp;b</d:href>
        <d:propstat><d:prop><d:resourcetype/></d:prop></d:propstat>
      </d:response>
    </d:multistatus>"#;
    let parsed = parse_multistatus(xml).unwrap();
    assert_eq!(parsed.len(), 2);
    assert!(parsed[0].is_collection);
    assert_eq!(parsed[0].getcontentlength, Some(42));
    assert_eq!(parsed[1].href, "/dav/a&b");
}

#[test]
fn connection_codes_and_identity_redact_secrets() {
    let conn = CloudConnection {
        url: "http://100.64.0.10:15244/dav/".into(),
        username: "mpt-user".into(),
        password: "secret-password".into(),
    };
    let encoded = conn.encode().unwrap();
    assert!(encoded.starts_with("mpt://cloud/"));
    assert_eq!(CloudConnection::decode(&encoded).unwrap(), conn);
    assert!(!format!("{conn:?}").contains("secret-password"));

    let identity = PublicInboxIdentity::create_new(None).unwrap();
    assert!(identity.inbox_id.starts_with("inbox-"));
    assert_ne!(identity.owner_key, identity.deposit_key);
    assert!(!format!("{identity:?}").contains(&identity.owner_key));
    let pair_code = identity.pairing().encode().unwrap();
    assert!(!pair_code.contains(&identity.owner_key));
    let parsed_pair = PublicInboxPairing::try_parse(&pair_code).unwrap();
    assert_eq!(parsed_pair.inbox_id, identity.inbox_id);
    assert_eq!(parsed_pair.deposit_key, identity.deposit_key);
    assert!(PublicInboxPairing::try_parse("mpt://pair/AAAA").is_none());

    let key = new_hex_key().unwrap();
    let link = LinkCodePayload {
        version: 1,
        conversation_id: "self-abc12345".into(),
        key: key.clone(),
        device_id: "pc-12345678".into(),
        name: "My PC".into(),
        address: "100.64.0.2".into(),
        port: 47165,
        platform: "windows".into(),
        cloud: Some(encoded),
    };
    let link_code = link.encode().unwrap();
    assert_eq!(LinkCodePayload::decode(&link_code).unwrap(), link);
    let legacy = link_code.replacen("mpt://assistant/", "mpt://link/", 1);
    assert_eq!(LinkCodePayload::decode(&legacy).unwrap(), link);

    let err_pair = Pairing::decode(&link_code).unwrap_err().to_string();
    assert!(err_pair.contains("assistant.link.preview"));
}

#[test]
fn openlist_runtime_resolution_and_maps_parsing() {
    let win = describe_target(
        OpenListRuntimeOrigin::ReleaseArchive,
        OpenListDesktopPlatform::Windows,
        OpenListArch::X64,
    );
    assert_eq!(win.asset_name(), "openlist-windows-amd64.zip");
    assert_eq!(win.executable_name(), "openlist.exe");

    let android = describe_target(
        OpenListRuntimeOrigin::EmbeddedAndroidLibrary,
        OpenListDesktopPlatform::Linux,
        OpenListArch::Arm64,
    );
    assert_eq!(android.asset_name(), "openlist-android-arm64.tar.gz");
    assert!(android.is_android());

    assert_eq!(
        layout_executable(Path::new("/data/openlist"), &win),
        PathBuf::from("/data/openlist/v4.2.6/openlist.exe")
    );
    assert_eq!(
        packaged_executable(Some(Path::new("/mod")), &win),
        Some(PathBuf::from("/mod/runtime/openlist/v4.2.6/openlist.exe"))
    );
    assert!(packaged_executable(None, &win).is_none());

    let ovr = Path::new("/opt/openlist");
    let pkg = Path::new("/mod/openlist");
    let inst = Path::new("/data/openlist");
    assert_eq!(
        select_desktop_executable(Some(ovr), Some(pkg), inst, |p| p == ovr || p == pkg),
        ovr
    );
    assert_eq!(
        select_desktop_executable(Some(ovr), Some(pkg), inst, |p| p == pkg),
        pkg
    );
    assert_eq!(
        select_desktop_executable(Some(ovr), Some(pkg), inst, |_| false),
        inst
    );

    assert_eq!(
        select_android_executable(None, Some(Path::new("/app/lib/arm64")), |p| {
            p == Path::new("/app/lib/arm64/libopenlist.so")
        }),
        Some(PathBuf::from("/app/lib/arm64/libopenlist.so"))
    );
    assert!(require_android_executable(None, Some(Path::new("/app/lib/arm64")), |_| false).is_err());

    let maps = "7f8c r-xp 0000 fd:00 1 /data/app/x/lib/arm64/libSystem.so\n\
                7f8d r-xp 0000 fd:00 2 /data/user/0/pkg/files/libopenlist.so\n\
                [anon:dalvik]\n";
    assert_eq!(
        native_library_dir_from_maps(maps),
        Some(PathBuf::from("/data/app/x/lib/arm64"))
    );
    assert_eq!(
        mapped_path("7f8c r-xp 0000 fd:00 1 /data/app/x/lib/arm64/libc.so\n"),
        Some("/data/app/x/lib/arm64/libc.so")
    );
    assert_eq!(
        parse_generated_admin_password("INFO starting\npassword: RandomPw!123\n"),
        Some("RandomPw!123".to_string())
    );
}

#[tokio::test]
async fn openlist_runtime_install_is_noop_when_binary_exists() {
    let root = TempRoot::new("ol-install");
    let target = mpt_transfer_cloud::openlist_runtime::detect_target().unwrap();
    let exe = layout_executable(root.path(), &target);
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"existing-openlist").unwrap();
    let runtime = OpenListRuntime::new(root.path().to_path_buf());
    let installed = runtime.install(&CancellationToken::new()).await.unwrap();
    assert_eq!(installed, exe);
    assert_eq!(std::fs::read(&exe).unwrap(), b"existing-openlist");
}

#[test]
fn cloud_account_rules_and_driver_additions() {
    let quark = provider_addition("quark", "cookie-val").unwrap();
    assert_eq!(quark["cookie"], "cookie-val");
    assert_eq!(quark["root_folder_id"], "0");
    let baidu = provider_addition("baidu", "refresh-val").unwrap();
    assert_eq!(baidu["refresh_token"], "refresh-val");
    assert_eq!(baidu["use_online_api"], true);
    assert!(provider_addition("other", "x").is_err());

    let acc = CloudAccount {
        id: "a".into(),
        provider_id: "quark".into(),
        display_name: "Q".into(),
        status: "ready".into(),
        folder_id: "/mount/MPT".into(),
        folder_name: "MPT".into(),
        storage_id: 1,
        mount_path: "/mount".into(),
        capacity: None,
        error: None,
        recovery: None,
    };
    let state = CloudAccountState {
        accounts: vec![acc],
        preferences: Default::default(),
    };
    let with_default = set_default_cloud_account(state.clone(), "a").unwrap();
    assert_eq!(with_default.preferences.default_account_id.as_deref(), Some("a"));
    let paused = pause_cloud_account_pure(state, "a", true).unwrap();
    assert!(set_default_cloud_account(paused.clone(), "a").is_err());
    let resumed = pause_cloud_account_pure(paused, "a", false).unwrap();
    assert_eq!(resumed.accounts[0].status, "blocked");
    assert_eq!(
        set_cloud_mode(Default::default(), "cloudOnly").unwrap().mode,
        "cloudOnly"
    );
    assert!(set_cloud_mode(Default::default(), "invalid").is_err());
}

#[test]
fn openlist_setup_matches_only_exact_saved_identity() {
    let users = vec![
        RelayAccount { id: 1, username: "mpt-otherdevice".into() },
        RelayAccount { id: 2, username: "mpt-mine".into() },
    ];
    assert!(match_saved_account(&users, None).is_none());
    assert!(
        match_saved_account(
            &users,
            Some(&RelayAccount { id: 1, username: "mpt-missing".into() })
        )
        .is_none()
    );
    assert_eq!(
        match_saved_account(
            &users,
            Some(&RelayAccount { id: 99, username: "mpt-mine".into() })
        )
        .unwrap()
        .id,
        2
    );
    assert_eq!(
        extract_base_path(&Url::parse("http://127.0.0.1:15244/dav/quark/MPT").unwrap()).unwrap(),
        "quark/MPT"
    );
    assert!(extract_base_path(&Url::parse("http://127.0.0.1:15244/dav/").unwrap()).is_err());
}

// ---- Async HTTP & end-to-end fixture tests ---------------------------------------------------

#[tokio::test]
async fn openlist_setup_creates_new_random_account_without_claiming_other_mpt_user() {
    let users: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![json!({
        "id": 7,
        "username": "mpt-foreign0001",
        "permission": RELAY_ACCOUNT_PERMISSION
    })]));
    let created_perms = Arc::new(Mutex::new(Vec::<i64>::new()));
    let u_srv = Arc::clone(&users);
    let p_srv = Arc::clone(&created_perms);
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/auth/login") => HttpResp::json(200, "OK", &json!({
            "code": 200,
            "data": { "token": "adm-tok" }
        })),
        ("GET", "/api/admin/user/list") => HttpResp::json(200, "OK", &json!({
            "code": 200,
            "data": { "content": *u_srv.lock().unwrap() }
        })),
        ("POST", "/api/admin/user/create") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            p_srv.lock().unwrap().push(body["permission"].as_i64().unwrap());
            let new_id = 42;
            u_srv.lock().unwrap().push(json!({
                "id": new_id,
                "username": body["username"]
            }));
            HttpResp::json(200, "OK", &json!({
                "code": 200,
                "data": { "id": new_id }
            }))
        }
        _ => HttpResp::status(404, "Not Found"),
    })
    .await;

    let dir_url = server.base_url.join("/dav/local/mpt-relay").unwrap();
    let cancel = CancellationToken::new();
    let acc = connect_relay_account(&server.base_url, "adm-pw", &dir_url, "relay-pw", None, &cancel)
        .await
        .unwrap();
    assert_eq!(acc.id, 42);
    assert!(acc.username.starts_with("mpt-"));
    assert_ne!(acc.username, "mpt-foreign0001");
    assert_eq!(*created_perms.lock().unwrap(), vec![RELAY_ACCOUNT_PERMISSION as i64]);
}

#[tokio::test]
async fn openlist_cloud_account_client_mount_prepare_and_proxy_guard() {
    let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let f_srv = Arc::clone(&files);
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/auth/login") => HttpResp::json(200, "OK", &json!({
            "code": 200,
            "data": { "token": "local-admin-tok" }
        })),
        ("POST", "/api/admin/storage/create") => HttpResp::json(200, "OK", &json!({
            "code": 200,
            "data": { "id": 9 }
        })),
        ("POST", "/api/fs/list") => HttpResp::json(200, "OK", &json!({
            "code": 200,
            "data": { "content": [] }
        })),
        ("POST", "/api/fs/mkdir") => HttpResp::json(200, "OK", &json!({ "code": 200, "data": null })),
        ("PUT", "/api/fs/put") => {
            let encoded = req.headers.get("file-path").unwrap();
            let path = percent_decode_strict(encoded).unwrap();
            f_srv.lock().unwrap().insert(path, req.body);
            HttpResp::json(200, "OK", &json!({ "code": 200, "data": null }))
        }
        ("POST", "/api/fs/get") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let path = body["path"].as_str().unwrap();
            if path.contains("evil") {
                HttpResp::json(200, "OK", &json!({
                    "code": 200,
                    "data": { "raw_url": "https://evil.example.test/steal" }
                }))
            } else {
                HttpResp::json(200, "OK", &json!({
                    "code": 200,
                    "data": { "raw_url": format!("/p{}", path) }
                }))
            }
        }
        ("GET", p) if p.starts_with("/p/") => {
            let key = &p[2..];
            match f_srv.lock().unwrap().get(key).cloned() {
                Some(data) => HttpResp::ok_bytes(data),
                None => HttpResp::status(404, "Not Found"),
            }
        }
        ("POST", "/api/fs/remove") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let dir = body["dir"].as_str().unwrap();
            for name in body["names"].as_array().unwrap() {
                f_srv.lock().unwrap().remove(&format!("{dir}/{}", name.as_str().unwrap()));
            }
            HttpResp::json(200, "OK", &json!({ "code": 200, "data": null }))
        }
        ("POST", "/api/admin/storage/delete") => HttpResp::json(200, "OK", &json!({ "code": 200, "data": null })),
        _ => HttpResp::status(404, "Not Found"),
    })
    .await;

    let cancel = CancellationToken::new();
    let mut client = OpenListCloudAccountClient::new(server.base_url.clone(), "pw".into()).unwrap();
    client.login(&cancel).await.unwrap();
    let sid = client.mount("quark", "cookie", "/mpt-acc", &cancel).await.unwrap();
    assert_eq!(sid, 9);
    client.prepare("/mpt-acc", "/mpt-acc/MPT-1", &cancel).await.unwrap();
    assert!(files.lock().unwrap().is_empty());
    // External non-/p/ raw_url must be rejected so admin token is never leaked.
    assert!(client.open_read("/mpt-acc", "/mpt-acc/evil.bin", &cancel).await.is_err());
    client.unmount(sid, &cancel).await.unwrap();
}

#[tokio::test]
async fn quark_share_client_isolates_owner_cookie_and_redacts_errors() {
    let saw_cookie_on_share = Arc::new(AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_cookie_on_share);
    let server = MockServer::start(move |req| {
        let p = req.path.as_str();
        if p.contains("sharepage/") || p.contains("file/share/download") || p.starts_with("/cdn/") {
            if req.headers.contains_key("cookie") {
                saw_flag.store(true, Ordering::SeqCst);
            }
        }
        if p.ends_with("/file/sort") {
            assert_eq!(req.headers.get("cookie").map(String::as_str), Some("owner-secret"));
            HttpResp::json(200, "OK", &json!({
                "status": 200, "code": 0,
                "data": { "list": [{ "fid": "fid-1", "file_name": "note.txt" }] }
            }))
        } else if p.ends_with("/share") {
            HttpResp::json(200, "OK", &json!({
                "status": 200, "code": 0,
                "data": { "task_id": "t1" }
            }))
        } else if p.ends_with("/task") {
            HttpResp::json(200, "OK", &json!({
                "status": 200, "code": 0,
                "data": { "status": 2, "share_id": "os-1" }
            }))
        } else if p.ends_with("/share/password") {
            HttpResp::json(200, "OK", &json!({
                "status": 200, "code": 0,
                "data": { "pwd_id": "pwd-1" }
            }))
        } else if p.ends_with("/share/sharepage/token") {
            if req.body.windows(7).any(|w| w == b"revoked") {
                HttpResp::json(200, "OK", &json!({
                    "status": 400, "code": 41001, "message": "owner-secret"
                }))
            } else {
                HttpResp::json(200, "OK", &json!({
                    "status": 200, "code": 0, "data": { "stoken": "st-1" }
                }))
            }
        } else if p.ends_with("/share/sharepage/detail") {
            HttpResp::json(200, "OK", &json!({
                "status": 200, "code": 0,
                "data": { "list": [{ "fid": "fid-1", "share_fid_token": "ft-1" }] }
            }))
        } else if p.ends_with("/file/share/download") {
            HttpResp::json(200, "OK", &json!({
                "status": 200, "code": 0,
                "data": [{ "download_url": format!("http://127.0.0.1:{}/cdn/obj", req.headers.get("host").unwrap().split(':').nth(1).unwrap()) }]
            }))
        } else if p == "/cdn/obj" {
            HttpResp::ok_bytes(b"hello quark".to_vec())
        } else {
            HttpResp::status(404, "Not Found")
        }
    })
    .await;

    let origin = server.base_url.join("/1/clouddrive/").unwrap();
    let cancel = CancellationToken::new();
    let client = QuarkShareClient::with_origins(origin.clone(), origin, true).unwrap();
    let desc = client
        .create("owner-secret", "/note.txt", Utc::now() + ChronoDuration::days(6), &cancel)
        .await
        .unwrap();
    assert_eq!(desc, QuarkShareDescriptor {
        share_id: "pwd-1".into(),
        file_id: "fid-1".into(),
        passcode: None,
    });
    let resp = client.open_read(&desc, &cancel).await.unwrap();
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"hello quark");
    assert!(!saw_cookie_on_share.load(Ordering::SeqCst));

    let err = client
        .open_read(
            &QuarkShareDescriptor { share_id: "revoked".into(), file_id: "f".into(), passcode: None },
            &cancel,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("41001"));
    assert!(!err.contains("owner-secret"));
}

#[tokio::test]
async fn webdav_redirect_strips_auth_and_rejects_foreign_http() {
    let saw_auth_on_redirect = Arc::new(AtomicBool::new(false));
    let auth_flag = Arc::clone(&saw_auth_on_redirect);
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/dav/dev/0123456789abcdef0123456789abcdef/payload") => HttpResp {
            status: 302,
            reason: "Found",
            headers: vec![("Location".into(), "/blob/same-host".into())],
            body: Vec::new(),
        },
        ("GET", "/blob/same-host") => {
            if req.headers.contains_key("authorization") {
                auth_flag.store(true, Ordering::SeqCst);
            }
            HttpResp::ok_bytes(b"payload-bytes".to_vec())
        }
        ("GET", "/dav/dev/fedcba9876543210fedcba9876543210/payload") => HttpResp {
            status: 302,
            reason: "Found",
            headers: vec![("Location".into(), "http://foreign.example.test/evil".into())],
            body: Vec::new(),
        },
        _ => HttpResp::status(404, "Not Found"),
    })
    .await;

    let root = TempRoot::new("dav-redir");
    let dav_url = server.base_url.join("/dav/").unwrap();
    let client = OpenListClient::new(dav_url.as_str(), "u", "secret-pw").unwrap();
    let cancel = CancellationToken::new();

    let good = CloudFile {
        version: 1,
        id: "0123456789abcdef0123456789abcdef".into(),
        name: "ok.bin".into(),
        size: 13,
        sender: "s".into(),
        created_at: Utc::now(),
    };
    let saved = client.download("dev", &good, root.path(), None, &cancel).await.unwrap();
    assert_eq!(std::fs::read(&saved).unwrap(), b"payload-bytes");
    assert!(!saw_auth_on_redirect.load(Ordering::SeqCst));

    let bad = CloudFile {
        version: 1,
        id: "fedcba9876543210fedcba9876543210".into(),
        name: "bad.bin".into(),
        size: 13,
        sender: "s".into(),
        created_at: Utc::now(),
    };
    let err = client.download("dev", &bad, root.path(), None, &cancel).await.unwrap_err();
    assert!(err.to_string().contains("HTTPS"));
}

#[tokio::test]
async fn public_inbox_dual_role_retry_and_redirect_refusal() {
    let registered = Arc::new(AtomicBool::new(false));
    let items: Arc<Mutex<HashMap<String, (Vec<u8>, String, String)>>> = Arc::new(Mutex::new(HashMap::new()));
    let receipts: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
    let deposit_attempts = Arc::new(AtomicUsize::new(0));

    let reg_s = Arc::clone(&registered);
    let items_s = Arc::clone(&items);
    let rec_s = Arc::clone(&receipts);
    let att_s = Arc::clone(&deposit_attempts);
    let identity = PublicInboxIdentity::create_new(None).unwrap();
    let owner_auth = format!(
        "Basic {}",
        mpt_transfer_cloud::redact::base64_standard_encode(
            format!("{}:{}", identity.inbox_id, identity.owner_key).as_bytes()
        )
    );
    let deposit_auth = format!(
        "Basic {}",
        mpt_transfer_cloud::redact::base64_standard_encode(
            format!("{}:{}", identity.inbox_id, identity.deposit_key).as_bytes()
        )
    );
    let oa = owner_auth.clone();
    let da = deposit_auth.clone();

    let server = MockServer::start(move |req| {
        let auth = req.headers.get("authorization").map(String::as_str).unwrap_or("");
        if req.method == "POST" && req.path == "/mpt/relay/v1/inboxes" {
            if auth != oa {
                return HttpResp::json(401, "Unauthorized", &json!({"error": "unauthorized"}));
            }
            let created = !reg_s.swap(true, Ordering::SeqCst);
            return HttpResp::json(if created { 201 } else { 200 }, "OK", &json!({
                "inboxId": "id", "created": created, "revision": 0
            }));
        }
        if req.path.starts_with("/mpt/relay/v1/inboxes/items/") && req.method == "PUT" {
            if auth != da {
                return HttpResp::json(403, "Forbidden", &json!({"error": "deposit_required"}));
            }
            let attempt = att_s.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == 1 && !reg_s.load(Ordering::SeqCst) {
                return HttpResp {
                    status: 503,
                    reason: "Service Unavailable",
                    headers: vec![
                        ("Content-Type".into(), "application/json".into()),
                        ("Retry-After".into(), "0".into()),
                    ],
                    body: serde_json::to_vec(&json!({"error": "inbox_not_ready"})).unwrap(),
                };
            }
            let id = req.path.rsplit('/').next().unwrap().to_string();
            let name = req.headers.get("x-mpt-name").cloned().unwrap_or_default();
            let kind = req.headers.get("x-mpt-kind").cloned().unwrap_or_else(|| "file".into());
            items_s.lock().unwrap().insert(id.clone(), (req.body.clone(), name, kind));
            return HttpResp::json(201, "Created", &json!({
                "itemId": id, "size": req.body.len(), "revision": 1
            }));
        }
        if req.path == "/mpt/relay/v1/inboxes/items" && req.method == "GET" {
            if auth != oa {
                return HttpResp::json(403, "Forbidden", &json!({"error": "owner_required"}));
            }
            let list: Vec<Value> = items_s
                .lock()
                .unwrap()
                .iter()
                .map(|(id, (body, enc_name, kind))| {
                    let name = if kind == "text" {
                        Value::Null
                    } else {
                        json!(percent_decode_strict(enc_name).unwrap())
                    };
                    json!({
                        "itemId": id,
                        "kind": kind,
                        "name": name,
                        "size": body.len(),
                        "createdAt": "2026-01-01T00:00:00Z"
                    })
                })
                .collect();
            return HttpResp::json(200, "OK", &json!({
                "revision": 1, "items": list, "hasMore": false
            }));
        }
        if req.path.ends_with("/receipt") && req.method == "POST" {
            if auth != oa {
                return HttpResp::json(403, "Forbidden", &json!({"error": "owner_required"}));
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let id = body["itemId"].as_str().unwrap().to_string();
            let mut rec = body.clone();
            rec["saved"] = json!(true);
            rec["duplicate"] = json!(false);
            rec_s.lock().unwrap().insert(id, rec.clone());
            return HttpResp::json(200, "OK", &rec);
        }
        if req.path.ends_with("/receipt") && req.method == "GET" {
            let id = req.path.split('/').nth(6).unwrap();
            return match rec_s.lock().unwrap().get(id).cloned() {
                Some(r) => HttpResp::json(200, "OK", &r),
                None => HttpResp::json(200, "OK", &json!({"itemId": id, "saved": false, "size": 10})),
            };
        }
        if req.path.starts_with("/mpt/relay/v1/inboxes/items/") && req.method == "GET" {
            if auth != oa {
                return HttpResp::json(403, "Forbidden", &json!({"error": "owner_required"}));
            }
            let id = req.path.rsplit('/').next().unwrap();
            return match items_s.lock().unwrap().get(id).cloned() {
                Some((body, enc_name, kind)) => {
                    let mut headers = vec![
                        ("X-MPT-Item-Id".into(), id.to_string()),
                        ("X-MPT-Kind".into(), kind.clone()),
                        ("X-MPT-Size".into(), body.len().to_string()),
                    ];
                    if kind != "text" {
                        headers.push(("X-MPT-Name".into(), enc_name));
                    }
                    HttpResp { status: 200, reason: "OK", headers, body }
                }
                None => HttpResp::json(404, "Not Found", &json!({"error": "unknown_item"})),
            };
        }
        HttpResp::status(404, "Not Found")
    })
    .await;

    let cancel = CancellationToken::new();
    let owner = PublicInboxClient::owner(&identity, Some(PublicInboxRetryPolicy::none()), Some(server.base_url.clone())).unwrap();
    let sender = PublicInboxClient::deposit(
        &identity.pairing(),
        Some(PublicInboxRetryPolicy {
            max_attempts: 4,
            initial_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(100),
        }),
        Some(server.base_url.clone()),
    )
    .unwrap();

    // Deposit cannot call owner operations.
    assert!(sender.poll(None, None, &cancel).await.is_err());

    let item_id = new_item_id().unwrap();
    let res = sender
        .deposit_text(&item_id, "你好 ✅", Some("dev-a"), Some("Alice"), None, None, &cancel)
        .await
        .unwrap();
    assert_eq!(res.attempts, 2);
    let reg = owner.register(&cancel).await.unwrap();
    assert!(reg.created);
    let page = owner.poll(None, None, &cancel).await.unwrap();
    assert_eq!(page.items.len(), 1);
    let mut dl = Vec::new();
    owner.download(&item_id, &mut dl, &cancel).await.unwrap();
    assert_eq!(String::from_utf8(dl).unwrap(), "你好 ✅");
    owner.acknowledge(&item_id, 10, None, Some("dev-b"), Some("Bob"), &cancel).await.unwrap();
    let receipt = sender.get_receipt(&item_id, &cancel).await.unwrap();
    assert!(receipt.saved);

    // Redirect must be refused outright.
    let redir_server = MockServer::start(|_| HttpResp {
        status: 302,
        reason: "Found",
        headers: vec![("Location".into(), "http://127.0.0.1:9/steal".into())],
        body: Vec::new(),
    })
    .await;
    let r_client = PublicInboxClient::owner(&identity, None, Some(redir_server.base_url.clone())).unwrap();
    let err = r_client.register(&cancel).await.unwrap_err();
    let p_err = err.downcast_ref::<PublicInboxError>().unwrap();
    assert_eq!(p_err.kind, PublicInboxErrorKind::Protocol);
}

#[tokio::test]
async fn shared_locator_and_cloud_relay_route_interoperability() {
    let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let f_srv = Arc::clone(&files);
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/mpt/relay/health") => HttpResp::json(200, "OK", &json!({
            "ok": true,
            "capabilities": { "sharedPayloadLocator": 1, "cloudPayloadStream": 1 }
        })),
        ("POST", CONVERSATIONS_PATH) => HttpResp::status(201, "Created"),
        ("GET", CHANGES_PATH) => HttpResp::json(200, "OK", &json!({ "revision": 3 })),
        ("MKCOL", _) => HttpResp::status(201, "Created"),
        ("PUT", p) if p.starts_with(DAV_PATH) => {
            f_srv.lock().unwrap().insert(p.to_string(), req.body);
            HttpResp::status(201, "Created")
        }
        ("GET", p) if p.starts_with(DAV_PATH) => match f_srv.lock().unwrap().get(p).cloned() {
            Some(b) => HttpResp::ok_bytes(b),
            None => HttpResp::status(404, "Not Found"),
        },
        ("PROPFIND", p) if p.starts_with(DAV_PATH) => {
            if p.ends_with("/payload") {
                return if f_srv.lock().unwrap().contains_key(p) {
                    HttpResp::xml("<D:multistatus xmlns:D=\"DAV:\"/>".into())
                } else {
                    HttpResp::status(404, "Not Found")
                };
            }
            let prefix = p.trim_end_matches('/');
            let mut body = String::from("<D:multistatus xmlns:D=\"DAV:\">");
            for key in f_srv.lock().unwrap().keys() {
                if let Some(parent) = key.rsplit_once('/').map(|(a, _)| a) {
                    if parent == prefix {
                        body.push_str(&format!("<D:response><D:href>{key}</D:href></D:response>"));
                    }
                }
            }
            body.push_str("</D:multistatus>");
            HttpResp::xml(body)
        }
        _ => HttpResp::status(404, "Not Found"),
    })
    .await;

    let conv = "shared-conv-1";
    let key = new_hex_key().unwrap();
    let cancel = CancellationToken::new();
    let root = TempRoot::new("shared-loc");
    let src_file = root.path().join("hello.bin");
    std::fs::write(&src_file, b"tail-bytes").unwrap();

    let msg = AssistantManifest {
        version: 1,
        id: new_item_id().unwrap(),
        kind: AssistantItemKind::File,
        text: None,
        name: Some("hello.bin".into()),
        size: 10,
        created_at: Utc::now(),
        sender_device_id: "pc-1".into(),
        sender_name: "PC".into(),
        target_device_id: None,
    };
    let pub_client = SharedLocatorClient::new(conv, &key, SharedRelayRoute::Public, Some(server.base_url.clone())).unwrap();
    let tail_client = SharedLocatorClient::new(conv, &key, SharedRelayRoute::Tail, Some(server.base_url.clone())).unwrap();
    let transfer = SharedLocatorTransfer::new(pub_client, tail_client, root.path().join("copy")).unwrap();
    let pub_res = transfer
        .publish(&msg, Some(&src_file), None, &|_| {}, &cancel)
        .await
        .unwrap();
    assert!(pub_res.tail_stored && pub_res.locator_published);

    let cloud_relay = CloudRelayClient::new(conv, &key, Some(server.base_url.clone())).unwrap();
    assert!(cloud_relay.available(&cancel).await.unwrap());
    let offer = CloudAttachmentOffer::create(conv, &msg).unwrap();
    let req = CloudPayloadRequest {
        request_id: new_id_hex_32().unwrap(),
        item_id: msg.id.clone(),
        capability: offer.capability.clone(),
        size: 10,
        expires_at: Utc::now() + ChronoDuration::minutes(1),
    };
    assert!(offer.matches(&req, conv, Utc::now()));
    assert!(!offer.matches(&req, "other-conv", Utc::now()));
    let loc = SharedLocator {
        version: 1,
        message: msg.clone(),
        payload_route: mpt_transfer_cloud::models::TAIL_PAYLOAD_ROUTE.into(),
    };
    assert!(loc.validate(Some(&msg.id)).is_ok());

    let pstore = CloudPayloadStore::new(root.path().join("cloud-payloads.json"));
    pstore
        .save(CloudPayloadMapping {
            offer: offer.clone(),
            account_id: "acc-1".into(),
            mount_path: "/mount".into(),
            object_path: "/mount/MPT/hello.bin".into(),
            uploaded: true,
            share: None,
        })
        .await
        .unwrap();
    assert_eq!(pstore.read().await.unwrap().len(), 1);

    assert_eq!(
        cloud_relay.read_payload_route(&msg, &cancel).await.as_deref(),
        Some("public-relay")
    );
}

#[tokio::test]
async fn execute_public_room_cloud_accounts_and_offline_page_paint() {
    let root = TempRoot::new("exec-all");
    let secrets = MemorySecretStore::new();
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let deny_flag = Arc::new(AtomicBool::new(false));
    let hits_s = Arc::clone(&auth_hits);
    let deny_s = Arc::clone(&deny_flag);
    let pub_key = new_hex_key().unwrap();
    let pk_s = pub_key.clone();

    let server = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", PUBLIC_ROOM_AUTH_PATH) => {
            hits_s.fetch_add(1, Ordering::SeqCst);
            if deny_s.load(Ordering::SeqCst) {
                HttpResp::json(403, "Forbidden", &json!({
                    "error": "enrollment_closed"
                }))
            } else {
                HttpResp::json(201, "Created", &json!({
                    "conversationId": "public-room-1",
                    "token": pk_s
                }))
            }
        }
        ("POST", CONVERSATIONS_PATH) => HttpResp::status(201, "Created"),
        ("GET", CHANGES_PATH) => HttpResp::json(200, "OK", &json!({ "revision": 1 })),
        ("PROPFIND", _) => HttpResp::xml("<D:multistatus xmlns:D=\"DAV:\"/>".into()),
        _ => HttpResp::status(404, "Not Found"),
    })
    .await;

    let ctx = register_context(
        root.path(),
        RuntimeOverrides {
            public_relay_base_url: Some(server.base_url.clone()),
            secret_store: Some(secrets.clone()),
            device_name: Some("Fixture PC".into()),
            ..Default::default()
        },
    );
    assert!(handles_command("file-transfer.cloud.accounts.inspect"));
    assert!(handles_command("file-transfer.assistant.public.join"));
    assert!(!handles_command("file-transfer.send.direct"));
    assert!(HANDLED_COMMANDS.len() >= 30);

    // Pure inspections make zero network requests.
    let acct = execute(root.path(), "file-transfer.cloud.accounts.inspect", json!({}))
        .await
        .unwrap();
    assert_eq!(acct["accounts"].as_array().unwrap().len(), 0);
    let _inspect = execute(root.path(), "file-transfer.assistant.inspect", json!({}))
        .await
        .unwrap();
    let _prefs = execute(root.path(), "file-transfer.assistant.preferences.inspect", json!({}))
        .await
        .unwrap();
    assert_eq!(auth_hits.load(Ordering::SeqCst), 0);

    // Blocked authorization & cancel never leak credentials.
    let blocked = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({ "providerId": "quark" }),
    )
    .await
    .unwrap();
    assert_eq!(blocked["state"], "blocked");
    let op = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({ "providerId": "baidu", "nativeAuthorizationAvailable": true }),
    )
    .await
    .unwrap();
    let op_id = op["operationId"].as_str().unwrap();
    execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.cancel",
        json!({ "operationId": op_id }),
    )
    .await
    .unwrap();
    let comp_err = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": op_id,
            "credential": "never-leak-this-token",
            "credentialKind": "refreshToken"
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!comp_err.contains("never-leak-this-token"));

    // Public room join, leave, restore private.
    secrets.save(MODULE_ID, "conversation-id", "priv-room").unwrap();
    secrets.save(MODULE_ID, "conversation-key", &new_hex_key().unwrap()).unwrap();
    let joined = execute(root.path(), "file-transfer.assistant.public.join", json!({}))
        .await
        .unwrap();
    assert_eq!(joined["joined"], true);
    let left = execute(root.path(), "file-transfer.assistant.public.leave", json!({}))
        .await
        .unwrap();
    assert_eq!(left["joined"], false);
    let back = execute(root.path(), "file-transfer.assistant.public.private", json!({}))
        .await
        .unwrap();
    assert_eq!(back["joined"], false);
    assert_eq!(secrets.read(MODULE_ID, "conversation-id").unwrap().as_deref(), Some("priv-room"));

    // Cloud-only queues attachment without dropping it.
    execute(
        root.path(),
        "file-transfer.cloud.accounts.preferences",
        json!({ "mode": "cloudOnly" }),
    )
    .await
    .unwrap();
    let pending_file = root.path().join("pending.txt");
    std::fs::write(&pending_file, b"pending cloud").unwrap();
    let sent = execute(
        root.path(),
        "file-transfer.assistant.send",
        json!({ "paths": [pending_file.to_string_lossy()] }),
    )
    .await
    .unwrap();
    assert_eq!(sent["accepted"], true);

    // Preferences update reports missing attachments and preserves drafts.
    let missing_path = root.path().join("missing.bin");
    let updated_prefs = execute(
        root.path(),
        "file-transfer.assistant.preferences.update",
        json!({ "draftText": "hello", "attachmentPaths": [pending_file.to_string_lossy(), missing_path.to_string_lossy()] }),
    )
    .await
    .unwrap();
    assert_eq!(updated_prefs["draftText"], "hello");
    assert_eq!(updated_prefs["missingAttachments"].as_array().unwrap().len(), 1);

    // Unknown background unit fails explicitly; valid unit exits cleanly on cancellation.
    let cancel = CancellationToken::new();
    assert!(run(root.path().to_path_buf(), "unknown-unit".into(), cancel.clone()).await.is_err());
    ctx.receiving_enabled.store(false, Ordering::SeqCst);
    let cancel_bg = cancel.child_token();
    let bg_root = root.path().to_path_buf();
    let bg = tokio::spawn(async move { run(bg_root, "relay-receive".into(), cancel_bg).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), bg).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn corrupted_state_files_are_never_overwritten() {
    let root = TempRoot::new("corrupt");
    let bad = "{not-valid-json";
    for file in [
        "preferences.json",
        "history.json",
        "publish-pending.json",
        "relay-account.json",
        "cloud-accounts.json",
    ] {
        std::fs::write(root.path().join(file), bad).unwrap();
    }
    let assistant_dir = root.path().join("assistant");
    std::fs::create_dir_all(&assistant_dir).unwrap();
    std::fs::write(assistant_dir.join("assistant.json"), bad).unwrap();

    assert!(read_preferences(&root.path().join("preferences.json")).await.is_err());
    assert!(TransferStore::new(root.path()).load().await.is_err());
    assert!(PublishQueue::new(root.path()).load().await.is_err());
    assert!(read_relay_account(&root.path().join("relay-account.json")).await.is_err());
    assert!(CloudAccountStore::new(root.path().join("cloud-accounts.json")).load().await.is_err());
    assert!(AssistantStore::new(assistant_dir.clone()).load().await.is_err());

    for file in [
        "preferences.json",
        "history.json",
        "publish-pending.json",
        "relay-account.json",
        "cloud-accounts.json",
    ] {
        assert_eq!(std::fs::read_to_string(root.path().join(file)).unwrap(), bad);
    }
    assert_eq!(
        std::fs::read_to_string(assistant_dir.join("assistant.json")).unwrap(),
        bad
    );
}
