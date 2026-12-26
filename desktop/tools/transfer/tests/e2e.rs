//! Isolated end-to-end integration tests for `mpt-transfer`.
//!
//! All tests use unique temporary directories, `MemorySecretStore`, and loopback TCP/HTTP fixtures
//! only. No test ever accesses real OS credentials, home data, user files, or external networks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use url::Url;

use mpt_file_transfer::codes::CloudConnection;
use mpt_file_transfer::encoding::new_uuid_n;
use mpt_transfer::{
    COMMANDS, DownloadsHook, InboxRelay, MemorySecretStore, NetworkHook, SERVICE_UNIT,
    SecretStore, TransferOverrides, execute, expand_env_path_with, list_commands,
    memory_secret_store, register_overrides, resolve_data_dir, resolve_legacy_module_dir, run,
    shutdown, subscribe_events,
};
use mpt_transfer_cloud::public_relay::{
    CHANGES_PATH, CONVERSATIONS_PATH, DAV_PATH, PUBLIC_ROOM_AUTH_PATH,
};
use mpt_transfer_cloud::redact::{new_hex_key, percent_decode_strict};
use mpt_transfer_cloud::secrets::MODULE_ID as CLOUD_MODULE_ID;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = new_uuid_n().unwrap_or_else(|_| "0123456789abcdef0123456789abcdef".to_string());
        let path = std::env::temp_dir().join(format!("mpt-c05-{label}-{}", &id[..12]));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct LoopbackNetwork {
    local_addr: String,
    listen_port: u16,
    peer_ports: Mutex<HashMap<String, u16>>,
}

impl LoopbackNetwork {
    fn new(listen_port: u16) -> Arc<Self> {
        Arc::new(Self {
            local_addr: "127.0.0.1".to_string(),
            listen_port,
            peer_ports: Mutex::new(HashMap::new()),
        })
    }

    fn map_peer(&self, device_id: &str, port: u16) {
        self.peer_ports
            .lock()
            .unwrap()
            .insert(device_id.to_string(), port);
    }
}

impl NetworkHook for LoopbackNetwork {
    fn local_addresses(&self) -> Vec<String> {
        vec![self.local_addr.clone()]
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

struct RecordingDownloads {
    published: Mutex<Vec<(PathBuf, Vec<u8>)>>,
}

impl DownloadsHook for RecordingDownloads {
    fn publish<'a>(
        &'a self,
        path: &'a Path,
        _cancel: CancellationToken,
    ) -> mpt_file_transfer::BoxFuture<'a, anyhow::Result<Option<String>>> {
        Box::pin(async move {
            let bytes = std::fs::read(path)?;
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            self.published
                .lock()
                .unwrap()
                .push((path.to_path_buf(), bytes));
            let _ = std::fs::remove_file(path);
            Ok(Some(format!("content://downloads/{name}")))
        })
    }
}

// ---- Minimal loopback HTTP/1.1 test fixture server ---------------------------------------------

struct HttpReq {
    method: String,
    path: String,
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

struct MockHttpServer {
    base_url: Url,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl MockHttpServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(HttpReq) -> HttpResp + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let h = Arc::clone(&handler);
                        tokio::spawn(async move {
                            let _ = handle_http(stream, h).await;
                        });
                    }
                }
            }
        });
        Self {
            base_url,
            stop,
            task,
        }
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.cancel();
        self.task.abort();
    }
}

async fn handle_http<F>(mut stream: TcpStream, handler: Arc<F>) -> std::io::Result<()>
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
    let path = match raw_target.split_once('?') {
        Some((p, _)) => p.to_string(),
        None => raw_target.to_string(),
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
        body = read_chunked(&mut stream, body).await?;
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

async fn read_chunked(stream: &mut TcpStream, mut buf: Vec<u8>) -> std::io::Result<Vec<u8>> {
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

fn decode_basic_user(headers: &HashMap<String, String>) -> String {
    let Some(auth) = headers.get("authorization") else {
        return String::new();
    };
    let Some(encoded) = auth.strip_prefix("Basic ") else {
        return String::new();
    };
    let Ok(bytes) = mpt_file_transfer::encoding::base64_url_decode(
        &encoded.replace('+', "-").replace('/', "_"),
    ) else {
        return String::new();
    };
    let text = String::from_utf8(bytes).unwrap_or_default();
    text.split(':').next().unwrap_or("").to_string()
}

fn free_loopback_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

async fn http_raw(port: u16, request: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header separator");
    let headers = String::from_utf8_lossy(&raw[..sep]).to_string();
    let status = headers
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, headers, raw[sep + 4..].to_vec())
}

async fn wait_for_json<F>(root: &Path, command: &str, pred: F) -> Value
where
    F: Fn(&Value) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut last = Value::Null;
    while tokio::time::Instant::now() < deadline {
        last = execute(root, command, json!({})).await.unwrap();
        if pred(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("timed out waiting on {command}; last={last}");
}

// ---- 1. Legacy/portable path resolution & command catalog --------------------------------------

#[test]
fn resolves_legacy_portable_direct_and_env_data_directories() {
    assert_eq!(list_commands().len(), 52);
    assert_eq!(COMMANDS.len(), 52);
    assert_eq!(SERVICE_UNIT, "file-transfer.service");

    let direct = TempDir::new("path-direct");
    std::fs::write(direct.join("preferences.json"), "{}").unwrap();
    assert_eq!(resolve_data_dir(direct.path()), direct.path());

    let runtime = TempDir::new("path-runtime");
    std::fs::create_dir_all(runtime.join("state")).unwrap();
    std::fs::create_dir_all(runtime.join("settings")).unwrap();
    assert_eq!(
        resolve_data_dir(runtime.path()),
        resolve_legacy_module_dir(runtime.path())
    );

    let legacy_existing = TempDir::new("path-legacy-existing");
    let nested = resolve_legacy_module_dir(legacy_existing.path());
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(legacy_existing.join("preferences.json"), "{}").unwrap();
    assert_eq!(resolve_data_dir(legacy_existing.path()), nested);

    let portable = TempDir::new("path-portable");
    std::fs::write(portable.join("portable.flag"), "").unwrap();
    assert_eq!(
        resolve_data_dir(portable.path()),
        resolve_legacy_module_dir(portable.path())
    );

    let expanded = expand_env_path_with("~/mpt/%DATA_DIR%/${SUB}/$TAIL", |name| match name {
        "HOME" | "USERPROFILE" => Some("/home/tester".to_string()),
        "DATA_DIR" => Some("root".to_string()),
        "SUB" => Some("sub".to_string()),
        "TAIL" => Some("leaf".to_string()),
        _ => None,
    });
    assert_eq!(
        expanded.to_string_lossy().replace('\\', "/"),
        "/home/tester/mpt/root/sub/leaf"
    );
}

// ---- 2. Unified secret vault (no plaintext fallback), pairing, direct TCP & WebDrop ------------

#[tokio::test]
async fn unified_vault_direct_transfer_webdrop_and_no_plaintext_secrets_file() {
    let dir_a = TempDir::new("e2e-a");
    let dir_b = TempDir::new("e2e-b");
    let secrets_a: Arc<MemorySecretStore> = memory_secret_store();
    let secrets_b: Arc<MemorySecretStore> = memory_secret_store();
    let port_b = free_loopback_port();
    let net_a = LoopbackNetwork::new(0);
    let net_b = LoopbackNetwork::new(port_b);
    let downloads_b = Arc::new(RecordingDownloads {
        published: Mutex::new(Vec::new()),
    });

    // Register runtime-style root for A to prove legacy subdir resolution end-to-end.
    std::fs::create_dir_all(dir_a.join("state")).unwrap();
    std::fs::create_dir_all(dir_a.join("settings")).unwrap();
    let data_dir_a = resolve_legacy_module_dir(dir_a.path());

    register_overrides(
        dir_a.path(),
        TransferOverrides {
            secret_store: Some(Arc::clone(&secrets_a) as Arc<dyn SecretStore>),
            network: Some(Arc::clone(&net_a) as Arc<dyn NetworkHook>),
            device_name: Some("Alpha PC".into()),
            local_addresses: Some(vec!["127.0.0.1".into()]),
            ..Default::default()
        },
    )
    .unwrap();
    register_overrides(
        dir_b.path(),
        TransferOverrides {
            secret_store: Some(Arc::clone(&secrets_b) as Arc<dyn SecretStore>),
            network: Some(Arc::clone(&net_b) as Arc<dyn NetworkHook>),
            downloads: Some(Arc::clone(&downloads_b) as Arc<dyn DownloadsHook>),
            device_name: Some("Beta Phone".into()),
            local_addresses: Some(vec!["127.0.0.1".into()]),
            ..Default::default()
        },
    )
    .unwrap();

    // Cold inspect initializes runtime, auto-starts receive by default, and writes no plaintext secrets.json.
    let inspect_a = execute(dir_a.path(), "file-transfer.inspect", json!({}))
        .await
        .unwrap();
    let id_a = inspect_a["localDeviceId"].as_str().unwrap().to_string();
    assert_eq!(inspect_a["receiving"], true);
    assert_eq!(inspect_a["tailnetListener"], true);
    assert!(!data_dir_a.join("secrets.json").exists());

    // Starting overrides on an already-active root fails explicitly.
    assert!(register_overrides(dir_a.path(), TransferOverrides::default()).is_err());

    // Unknown service unit fails explicitly.
    assert!(run(dir_a.path().to_path_buf(), "bogus.service".into(), CancellationToken::new()).await.is_err());

    let mut events_a = subscribe_events(dir_a.path()).unwrap();

    // Start B via the real `file-transfer.service` unit.
    let cancel_b = CancellationToken::new();
    let svc_b = {
        let root_b = dir_b.path().to_path_buf();
        let tok = cancel_b.clone();
        tokio::spawn(async move { run(root_b, SERVICE_UNIT.to_string(), tok).await })
    };
    let b_ready = wait_for_json(dir_b.path(), "file-transfer.assistant.inspect", |v| {
        v["receivingDetails"]["tailnetListener"] == true
    })
    .await;
    assert_eq!(b_ready["receiving"], true);
    let id_b = b_ready["identity"]["id"].as_str().unwrap().to_string();
    net_a.map_peer(&id_b, port_b);

    // Pair A -> B using the shared vault (secret lands in MemorySecretStore, never on disk).
    let pair_b = execute(dir_b.path(), "file-transfer.pairing", json!({}))
        .await
        .unwrap();
    let preview = execute(
        dir_a.path(),
        "file-transfer.pair.preview",
        json!({ "code": pair_b["code"] }),
    ).await.unwrap();
    assert_eq!(preview["name"], "Beta Phone");
    assert_eq!(preview["deviceId"], id_b);
    assert!(secrets_b.read(CLOUD_MODULE_ID, "inbox-identity").unwrap().is_some());
    assert!(!dir_b.join("secrets.json").exists());

    execute(
        dir_a.path(),
        "file-transfer.pair.import",
        json!({ "code": pair_b["code"] }),
    )
    .await
    .unwrap();
    assert!(
        secrets_a
            .read(CLOUD_MODULE_ID, &format!("peer-{id_b}"))
            .unwrap()
            .is_some()
    );
    assert!(
        secrets_a
            .read(CLOUD_MODULE_ID, &format!("inbox-deposit-{id_b}"))
            .unwrap()
            .is_some()
    );
    assert!(!data_dir_a.join("secrets.json").exists());

    let check = execute(
        dir_a.path(),
        "file-transfer.peer.check",
        json!({ "deviceId": id_b }),
    )
    .await
    .unwrap();
    assert_eq!(check["state"], "online");
    assert_eq!(check["supportsControl"], false);

    // Send assistant attachment directly over loopback TCP and verify receipt + event emission.
    let file_path = dir_a.join("hello-c05.txt");
    std::fs::write(&file_path, b"integrated direct transfer bytes").unwrap();
    let sent = execute(
        dir_a.path(),
        "file-transfer.assistant.send",
        json!({
            "paths": [file_path.to_string_lossy()],
            "targetDeviceId": id_b,
        }),
    )
    .await
    .unwrap();
    let item_id = sent["itemIds"][0].as_str().unwrap().to_string();

    wait_for_json(dir_a.path(), "file-transfer.assistant.inspect", |v| {
        v["items"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|i| i["id"] == item_id && i["state"] == "delivered")
        })
    })
    .await;
    assert!(!downloads_b.published.lock().unwrap().is_empty());

    // Event stream should have received a monotonic event from the assistant send/receipt.
    let evt = tokio::time::timeout(Duration::from_secs(2), events_a.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(evt.seq >= 1);

    // WebDrop end-to-end through `mpt_transfer::execute` on loopback.
    let drop_info = execute(
        dir_a.path(),
        "file-transfer.drop.create",
        json!({ "path": file_path.to_string_lossy(), "ttlSeconds": 120, "maxDownloads": 1 }),
    )
    .await
    .unwrap();
    let drop_id = drop_info["id"].as_str().unwrap().to_string();
    let drop_token = drop_info["token"].as_str().unwrap().to_string();
    let drop_port = drop_info["port"].as_u64().unwrap() as u16;
    let (status, _, body) = http_raw(
        drop_port,
        &format!("GET /d/{drop_token}/download HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body, b"integrated direct transfer bytes");
    let revoked = execute(
        dir_a.path(),
        "file-transfer.drop.revoke",
        json!({ "id": drop_id }),
    )
    .await
    .unwrap();
    assert_eq!(revoked["revoked"], true);

    // Self-pair rejected; secret stays exclusively in MemorySecretStore.
    let pair_a = execute(dir_a.path(), "file-transfer.pairing", json!({}))
        .await
        .unwrap();
    assert!(
        execute(
            dir_a.path(),
            "file-transfer.pair.import",
            json!({ "code": pair_a["code"] }),
        )
        .await
        .is_err()
    );
    assert!(!id_a.is_empty());
    assert!(!data_dir_a.join("secrets.json").exists());
    assert!(!dir_b.join("secrets.json").exists());

    cancel_b.cancel();
    tokio::time::timeout(Duration::from_secs(5), svc_b)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    shutdown(dir_a.path()).await.unwrap();
    shutdown(dir_b.path()).await.unwrap();
}

// ---- 3. Cloud/OpenList WebDAV relay + redirect auth stripping + cloud accounts policy ----------

#[tokio::test]
async fn webdav_relay_cloud_accounts_and_openlist_preconditions_work_on_loopback() {
    let storage: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let auth_leaked = Arc::new(AtomicBool::new(false));
    let store_srv = Arc::clone(&storage);
    let leak_srv = Arc::clone(&auth_leaked);

    let server = MockHttpServer::start(move |req| {
        let p = req.path.as_str();
        match (req.method.as_str(), p) {
            ("PROPFIND", "/dav/") => HttpResp::xml("<D:multistatus xmlns:D=\"DAV:\"/>".into()),
            ("PROPFIND", path) if path.starts_with("/dav/") => {
                let prefix = path.trim_end_matches('/');
                let mut xml = String::from("<D:multistatus xmlns:D=\"DAV:\">");
                let mut seen = std::collections::HashSet::new();
                for k in store_srv.lock().unwrap().keys() {
                    if let Some(rest) = k.strip_prefix(&format!("{prefix}/")) {
                        if let Some((child, _)) = rest.split_once('/') {
                            if seen.insert(child.to_string()) {
                                xml.push_str(&format!(
                                    "<D:response><D:href>{prefix}/{child}/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>"
                                ));
                            }
                        }
                    }
                }
                xml.push_str("</D:multistatus>");
                HttpResp::xml(xml)
            }
            ("MKCOL", _) => HttpResp::status(201, "Created"),
            ("PUT", path) if path.starts_with("/dav/") => {
                store_srv.lock().unwrap().insert(path.to_string(), req.body);
                HttpResp::status(201, "Created")
            }
            ("GET", path) if path.starts_with("/dav/") && path.ends_with("/payload") => HttpResp {
                status: 302,
                reason: "Found",
                headers: vec![("Location".into(), format!("/blob{path}"))],
                body: Vec::new(),
            },
            ("GET", path) if path.starts_with("/blob/") => {
                if req.headers.contains_key("authorization") {
                    leak_srv.store(true, Ordering::SeqCst);
                }
                let key = &path["/blob".len()..];
                match store_srv.lock().unwrap().get(key).cloned() {
                    Some(b) => HttpResp::ok_bytes(b),
                    None => HttpResp::status(404, "Not Found"),
                }
            }
            ("GET", path) if path.starts_with("/dav/") => {
                match store_srv.lock().unwrap().get(path).cloned() {
                    Some(b) => HttpResp::ok_bytes(b),
                    None => HttpResp::status(404, "Not Found"),
                }
            }
            _ => HttpResp::status(404, "Not Found"),
        }
    })
    .await;

    let root = TempDir::new("e2e-cloud");
    let secrets = memory_secret_store();
    register_overrides(
        root.path(),
        TransferOverrides {
            secret_store: Some(Arc::clone(&secrets) as Arc<dyn SecretStore>),
            public_relay_base_url: Some(server.base_url.clone()),
            device_name: Some("Cloud Tester".into()),
            local_addresses: Some(vec!["127.0.0.1".into()]),
            ..Default::default()
        },
    )
    .unwrap();

    // openlist.connect fails honestly when managed OpenList isn't started yet.
    assert!(
        execute(
            root.path(),
            "file-transfer.openlist.connect",
            json!({ "url": server.base_url.join("/dav/local/mpt").unwrap().as_str() }),
        )
        .await
        .is_err()
    );
    execute(root.path(), "file-transfer.openlist.stop", json!({}))
        .await
        .unwrap();

    // Import WebDAV connection code -> verified against loopback server & password stored in vault.
    let dav_url = server.base_url.join("/dav/").unwrap().to_string();
    let conn = CloudConnection {
        url: dav_url.clone(),
        username: "mpt-user".into(),
        password: "super-secret-dav-password".into(),
    };
    let code = conn.encode().unwrap();
    let imported = execute(
        root.path(),
        "file-transfer.cloud.import",
        json!({ "code": code }),
    )
    .await
    .unwrap();
    assert_eq!(imported["connected"], true);
    assert_eq!(
        secrets.read(CLOUD_MODULE_ID, "password").unwrap().as_deref(),
        Some("super-secret-dav-password")
    );
    let prefs_raw = std::fs::read_to_string(root.join("preferences.json")).unwrap();
    assert!(!prefs_raw.contains("super-secret-dav-password"));
    assert!(!root.join("secrets.json").exists());

    // Check & export roundtrip.
    let checked = execute(root.path(), "file-transfer.cloud.check", json!({}))
        .await
        .unwrap();
    assert_eq!(checked["connected"], true);
    let exported = execute(root.path(), "file-transfer.cloud.export", json!({}))
        .await
        .unwrap();
    assert_eq!(
        CloudConnection::decode(exported["code"].as_str().unwrap()).unwrap(),
        conn
    );

    // Upload to self recipient, list, and download verifying redirect strips Authorization header.
    let local_id = execute(root.path(), "file-transfer.inspect", json!({}))
        .await
        .unwrap()["localDeviceId"]
        .as_str()
        .unwrap()
        .to_string();
    execute(
        root.path(),
        "file-transfer.configure",
        json!({ "recipient": local_id }),
    )
    .await
    .unwrap();
    let src = root.join("cloud-doc.txt");
    std::fs::write(&src, b"cloud payload bytes").unwrap();
    execute(
        root.path(),
        "file-transfer.send.cloud",
        json!({ "paths": [src.to_string_lossy()], "peerId": local_id }),
    )
    .await
    .unwrap();
    wait_for_json(root.path(), "file-transfer.inspect", |v| {
        v["busy"] == false && v["batchResult"].is_object()
    })
    .await;

    let listed = execute(root.path(), "file-transfer.cloud.list", json!({}))
        .await
        .unwrap();
    let arr = listed.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "cloud-doc.txt");

    execute(
        root.path(),
        "file-transfer.cloud.download",
        json!({ "file": arr[0] }),
    )
    .await
    .unwrap();
    wait_for_json(root.path(), "file-transfer.inspect", |v| {
        v["busy"] == false
            && v["batchResult"]["outcomes"]
                .as_array()
                .is_some_and(|o| o.iter().any(|x| x["delivery"] == "relay-downloaded"))
    })
    .await;
    assert!(!auth_leaked.load(Ordering::SeqCst));
    assert_eq!(
        std::fs::read(root.join("incoming").join("cloud-doc.txt")).unwrap(),
        b"cloud payload bytes"
    );

    // Unified cloud.accounts.* state lives solely in CloudContext (begin -> cancel -> complete refused).
    let op = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.begin",
        json!({ "providerId": "quark", "nativeAuthorizationAvailable": true }),
    )
    .await
    .unwrap();
    let op_id = op["operationId"].as_str().unwrap().to_string();
    let status = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.status",
        json!({ "operationId": op_id }),
    )
    .await
    .unwrap();
    assert_eq!(status["state"], "waiting");
    execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.cancel",
        json!({ "operationId": op_id }),
    )
    .await
    .unwrap();
    let err = execute(
        root.path(),
        "file-transfer.cloud.accounts.authorize.complete",
        json!({
            "operationId": op_id,
            "credential": "secret-cookie-must-not-leak",
            "credentialKind": "cookie"
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!err.contains("secret-cookie-must-not-leak"));

    // Switching to cloudOnly blocks direct sends and persists cleanly.
    let acct_after = execute(
        root.path(),
        "file-transfer.cloud.accounts.preferences",
        json!({ "mode": "cloudOnly" }),
    )
    .await
    .unwrap();
    assert_eq!(acct_after["preferences"]["mode"], "cloudOnly");
    assert!(
        execute(
            root.path(),
            "file-transfer.send.direct",
            json!({ "paths": [src.to_string_lossy()] }),
        )
        .await
        .is_err()
    );

    shutdown(root.path()).await.unwrap();
}

// ---- 4. Public relay shared assistant sync + public room + paired inbox background loops -------

#[tokio::test]
async fn public_relay_sync_public_room_and_paired_inbox_loops_work_end_to_end() {
    let dav_store: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let dav_puts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let inbox_items: Arc<
        Mutex<HashMap<(String, String), (Vec<u8>, String, String, String, String)>>,
    > = Arc::new(Mutex::new(HashMap::new()));
    let inbox_receipts: Arc<Mutex<HashMap<(String, String), Value>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let deny_public = Arc::new(AtomicBool::new(false));
    let pub_room_key = new_hex_key().unwrap();
    let auth_hits = Arc::new(AtomicUsize::new(0));

    let dav_s = Arc::clone(&dav_store);
    let puts_s = Arc::clone(&dav_puts);
    let items_s = Arc::clone(&inbox_items);
    let rec_s = Arc::clone(&inbox_receipts);
    let deny_s = Arc::clone(&deny_public);
    let prk_s = pub_room_key.clone();
    let hits_s = Arc::clone(&auth_hits);

    let relay_srv = MockHttpServer::start(move |req| {
        let p = req.path.as_str();
        if req.method == "POST" && p == PUBLIC_ROOM_AUTH_PATH {
            hits_s.fetch_add(1, Ordering::SeqCst);
            return if deny_s.load(Ordering::SeqCst) {
                HttpResp::json(403, "Forbidden", &json!({ "error": "enrollment_closed" }))
            } else {
                HttpResp::json(
                    201,
                    "Created",
                    &json!({ "conversationId": "public-room-c05", "token": prk_s }),
                )
            };
        }
        if req.method == "POST" && p == CONVERSATIONS_PATH {
            return HttpResp::status(201, "Created");
        }
        if req.method == "GET" && p == CHANGES_PATH {
            return HttpResp::json(200, "OK", &json!({ "revision": 7 }));
        }
        if req.method == "GET" && p == "/mpt/relay/health" {
            return HttpResp::json(
                200,
                "OK",
                &json!({ "ok": true, "capabilities": {} }),
            );
        }
        if req.method == "POST" && p == "/mpt/relay/v1/inboxes" {
            return HttpResp::json(
                201,
                "Created",
                &json!({ "inboxId": "inbox-ok", "created": true, "revision": 0 }),
            );
        }
        if req.method == "PUT" && p.starts_with("/mpt/relay/v1/inboxes/items/") {
            let inbox_id = decode_basic_user(&req.headers);
            let id = p.rsplit('/').next().unwrap().to_string();
            let kind = req
                .headers
                .get("x-mpt-kind")
                .cloned()
                .unwrap_or_else(|| "text".into());
            let name = req.headers.get("x-mpt-name").cloned().unwrap_or_default();
            let sender_id = req
                .headers
                .get("x-mpt-sender-device-id")
                .cloned()
                .unwrap_or_default();
            let sender_name = req
                .headers
                .get("x-mpt-sender-name")
                .cloned()
                .unwrap_or_default();
            items_s.lock().unwrap().insert(
                (inbox_id, id.clone()),
                (req.body.clone(), kind, name, sender_id, sender_name),
            );
            return HttpResp::json(
                201,
                "Created",
                &json!({ "itemId": id, "size": req.body.len(), "revision": 1 }),
            );
        }
        if req.method == "GET" && p == "/mpt/relay/v1/inboxes/items" {
            let inbox_id = decode_basic_user(&req.headers);
            let list: Vec<Value> = items_s
                .lock()
                .unwrap()
                .iter()
                .filter(|((owner, _), _)| owner == &inbox_id)
                .map(|((_, id), (body, kind, enc_name, sender_id, sender_name))| {
                    let name = if kind == "text" {
                        Value::Null
                    } else {
                        json!(percent_decode_strict(enc_name).unwrap_or_default())
                    };
                    json!({
                        "itemId": id,
                        "kind": kind,
                        "name": name,
                        "size": body.len(),
                        "createdAt": "2026-12-26T00:00:00Z",
                        "senderDeviceId": sender_id,
                        "senderName": if sender_name.is_empty() { Value::Null } else { json!(percent_decode_strict(sender_name).unwrap_or_default()) },
                    })
                })
                .collect();
            return HttpResp::json(
                200,
                "OK",
                &json!({ "revision": list.len() as i64, "items": list, "hasMore": false }),
            );
        }
        if req.method == "POST" && p.ends_with("/receipt") {
            let inbox_id = decode_basic_user(&req.headers);
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let id = body["itemId"].as_str().unwrap().to_string();
            let mut rec = body.clone();
            rec["saved"] = json!(true);
            rec["duplicate"] = json!(false);
            rec_s.lock().unwrap().insert((inbox_id, id), rec.clone());
            return HttpResp::json(200, "OK", &rec);
        }
        if req.method == "GET" && p.ends_with("/receipt") {
            let inbox_id = decode_basic_user(&req.headers);
            let id = p.split('/').nth(6).unwrap_or("").to_string();
            return match rec_s.lock().unwrap().get(&(inbox_id, id)).cloned() {
                Some(r) => HttpResp::json(200, "OK", &r),
                None => HttpResp::status(404, "Not Found"),
            };
        }
        if req.method == "GET" && p.starts_with("/mpt/relay/v1/inboxes/items/") {
            let inbox_id = decode_basic_user(&req.headers);
            let id = p.rsplit('/').next().unwrap().to_string();
            return match items_s.lock().unwrap().get(&(inbox_id, id.clone())).cloned() {
                Some((body, kind, enc_name, sender_id, sender_name)) => {
                    let mut headers = vec![
                        ("X-MPT-Item-Id".into(), id.to_string()),
                        ("X-MPT-Kind".into(), kind.clone()),
                        ("X-MPT-Size".into(), body.len().to_string()),
                    ];
                    if kind != "text" && !enc_name.is_empty() {
                        headers.push(("X-MPT-Name".into(), enc_name));
                    }
                    if !sender_id.is_empty() {
                        headers.push(("X-MPT-Sender-Device-Id".into(), sender_id));
                    }
                    if !sender_name.is_empty() {
                        headers.push(("X-MPT-Sender-Name".into(), sender_name));
                    }
                    HttpResp {
                        status: 200,
                        reason: "OK",
                        headers,
                        body,
                    }
                }
                None => HttpResp::status(404, "Not Found"),
            };
        }
        if req.method == "MKCOL" && p.starts_with(DAV_PATH) {
            return HttpResp::status(201, "Created");
        }
        if req.method == "PUT" && p.starts_with(DAV_PATH) {
            dav_s.lock().unwrap().insert(p.to_string(), req.body);
            puts_s.lock().unwrap().push(p.to_string());
            return HttpResp::status(201, "Created");
        }
        if req.method == "GET" && p.starts_with(DAV_PATH) {
            return match dav_s.lock().unwrap().get(p).cloned() {
                Some(b) => HttpResp::ok_bytes(b),
                None => HttpResp::status(404, "Not Found"),
            };
        }
        if req.method == "PROPFIND" && p.starts_with(DAV_PATH) {
            let prefix = p.trim_end_matches('/');
            let mut xml = String::from("<D:multistatus xmlns:D=\"DAV:\">");
            let mut seen = std::collections::HashSet::new();
            for key in dav_s.lock().unwrap().keys() {
                if let Some(rest) = key.strip_prefix(&format!("{prefix}/")) {
                    if let Some((seg, _)) = rest.split_once('/') {
                        if seen.insert(seg.to_string()) {
                            xml.push_str(&format!("<D:response><D:href>{prefix}/{seg}/</D:href></D:response>"));
                        }
                    } else if seen.insert(rest.to_string()) {
                        xml.push_str(&format!("<D:response><D:href>{prefix}/{rest}</D:href></D:response>"));
                    }
                }
            }
            xml.push_str("</D:multistatus>");
            return HttpResp::xml(xml);
        }
        HttpResp::status(404, "Not Found")
    })
    .await;

    let dir_a = TempDir::new("relay-a");
    let dir_b = TempDir::new("relay-b");
    let sec_a = memory_secret_store();
    let sec_b = memory_secret_store();
    let net_a = LoopbackNetwork::new(0);
    let net_b = LoopbackNetwork::new(0);

    let make_ovr = |sec: Arc<MemorySecretStore>, net: Arc<LoopbackNetwork>, name: &str| {
        TransferOverrides {
            secret_store: Some(sec as Arc<dyn SecretStore>),
            public_relay_base_url: Some(relay_srv.base_url.clone()),
            inbox_relays: Some(vec![InboxRelay {
                id: "public".into(),
                address: relay_srv.base_url.clone(),
            }]),
            network: Some(net as Arc<dyn NetworkHook>),
            device_name: Some(name.into()),
            local_addresses: Some(vec!["127.0.0.1".into()]),
            ..Default::default()
        }
    };
    register_overrides(dir_a.path(), make_ovr(Arc::clone(&sec_a), net_a, "Relay PC")).unwrap();
    register_overrides(dir_b.path(), make_ovr(Arc::clone(&sec_b), net_b, "Relay Phone")).unwrap();

    // Pure cold inspect makes zero public-room enrollment calls.
    let _ = execute(dir_a.path(), "file-transfer.assistant.inspect", json!({}))
        .await
        .unwrap();
    assert_eq!(auth_hits.load(Ordering::SeqCst), 0);

    // Public room denied (403) records public-denied; then allowed join succeeds; private restores.
    let priv_cid = sec_a
        .read(CLOUD_MODULE_ID, "conversation-id")
        .unwrap()
        .unwrap();
    deny_public.store(true, Ordering::SeqCst);
    assert!(
        execute(dir_a.path(), "file-transfer.assistant.public.join", json!({}))
            .await
            .is_err()
    );
    let denied_state = execute(dir_a.path(), "file-transfer.assistant.inspect", json!({}))
        .await
        .unwrap();
    assert_eq!(denied_state["identity"]["publicRoomState"], "public-denied");
    let id_a = denied_state["identity"]["id"].as_str().unwrap().to_string();

    deny_public.store(false, Ordering::SeqCst);
    let joined = execute(dir_a.path(), "file-transfer.assistant.public.join", json!({}))
        .await
        .unwrap();
    assert_eq!(joined["joined"], true);
    let left = execute(dir_a.path(), "file-transfer.assistant.public.leave", json!({}))
        .await
        .unwrap();
    assert_eq!(left["joined"], false);
    let back = execute(dir_a.path(), "file-transfer.assistant.public.private", json!({}))
        .await
        .unwrap();
    assert_eq!(back["joined"], false);
    assert_eq!(
        sec_a.read(CLOUD_MODULE_ID, "conversation-id").unwrap().as_deref(),
        Some(priv_cid.as_str())
    );

    // Link B into A's shared conversation and sync a shared message over the loopback relay.
    let link_code = execute(dir_a.path(), "file-transfer.assistant.link.export", json!({}))
        .await
        .unwrap()["code"]
        .as_str()
        .unwrap()
        .to_string();
    execute(
        dir_b.path(),
        "file-transfer.assistant.link.import",
        json!({ "code": link_code }),
    )
    .await
    .unwrap();
    let shared_sent = execute(
        dir_a.path(),
        "file-transfer.assistant.send",
        json!({ "text": "hello shared relay" }),
    )
    .await
    .unwrap();
    let shared_id = shared_sent["itemIds"][0].as_str().unwrap().to_string();
    let expected_manifest_path =
        format!("{DAV_PATH}assistant/{priv_cid}/{shared_id}/manifest.json");
    let count_puts = |target: &str| {
        dav_puts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.as_str() == target)
            .count()
    };
    assert_eq!(
        count_puts(&expected_manifest_path),
        0,
        "item {shared_id} must not be published before explicit sync; puts={:?}",
        *dav_puts.lock().unwrap()
    );

    let sync_a = execute(dir_a.path(), "file-transfer.assistant.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(
        sync_a["sync"]["published"],
        1,
        "explicit sync should publish {shared_id} once; sync={} relay={} puts={:?} items={}",
        sync_a["sync"],
        sync_a["relay"],
        *dav_puts.lock().unwrap(),
        sync_a["items"]
    );
    assert_eq!(sync_a["relay"]["state"], "available");
    assert_eq!(count_puts(&expected_manifest_path), 1);
    let stored_manifest: Value = {
        let store = dav_store.lock().unwrap();
        let bytes = store
            .get(&expected_manifest_path)
            .expect("published manifest must exist on relay");
        serde_json::from_slice(bytes).unwrap()
    };
    assert_eq!(stored_manifest["id"], shared_id);
    assert_eq!(stored_manifest["kind"], "text");
    assert_eq!(stored_manifest["text"], "hello shared relay");
    assert_eq!(
        stored_manifest["size"].as_u64(),
        Some("hello shared relay".len() as u64)
    );
    assert_eq!(stored_manifest["senderDeviceId"], id_a);
    assert!(stored_manifest["targetDeviceId"].is_null());
    assert!(
        sync_a["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == shared_id && i["state"] == "stored")
    );

    let sync_b = execute(dir_b.path(), "file-transfer.assistant.sync", json!({}))
        .await
        .unwrap();
    let id_b_shared = sync_b["identity"]["id"].as_str().unwrap().to_string();
    assert_eq!(sync_b["sync"]["received"], 1);
    assert!(sync_b["items"].as_array().unwrap().iter().any(|i| {
        i["id"] == shared_id
            && i["text"] == "hello shared relay"
            && i["state"] == "available"
            && i["receiptAt"].is_string()
    }));
    let expected_receipt_path =
        format!("{DAV_PATH}assistant/{priv_cid}/{shared_id}/receipts/{id_b_shared}.json");
    assert!(dav_store.lock().unwrap().contains_key(&expected_receipt_path));
    // A confirms B as a conversation member after reading B's receipt/manifest.
    let sync_a2 = execute(dir_a.path(), "file-transfer.assistant.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(sync_a2["sync"]["published"], 0);
    assert_eq!(count_puts(&expected_manifest_path), 1);
    assert!(sync_a2["identity"]["ownDevices"].as_u64().unwrap() >= 1);

    // Start both runtimes via `file-transfer.service` and test paired inbox delivery + receipt!
    let pair_b = execute(dir_b.path(), "file-transfer.pairing", json!({}))
        .await
        .unwrap();
    let id_b = execute(dir_b.path(), "file-transfer.inspect", json!({}))
        .await
        .unwrap()["localDeviceId"]
        .as_str()
        .unwrap()
        .to_string();
    execute(
        dir_a.path(),
        "file-transfer.pair.import",
        json!({ "code": pair_b["code"] }),
    )
    .await
    .unwrap();

    // Force direct path unreachable by mapping B to unused port 1; deposit inbox delivers it.
    let cancel_svc = CancellationToken::new();
    let svc_a = {
        let r = dir_a.path().to_path_buf();
        let c = cancel_svc.clone();
        tokio::spawn(async move { run(r, SERVICE_UNIT.to_string(), c).await })
    };
    let svc_b = {
        let r = dir_b.path().to_path_buf();
        let c = cancel_svc.clone();
        tokio::spawn(async move { run(r, SERVICE_UNIT.to_string(), c).await })
    };

    let inbox_sent = execute(
        dir_a.path(),
        "file-transfer.assistant.send",
        json!({
            "text": "offline paired inbox message",
            "targetDeviceId": id_b,
        }),
    )
    .await
    .unwrap();
    let inbox_item_id = inbox_sent["itemIds"][0].as_str().unwrap().to_string();

    // B receives and acknowledges over inbox-receive, A confirms receipt and marks delivered!
    wait_for_json(dir_b.path(), "file-transfer.assistant.inspect", |v| {
        v["items"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|i| i["id"] == inbox_item_id && i["text"] == "offline paired inbox message")
        })
    })
    .await;
    wait_for_json(dir_a.path(), "file-transfer.assistant.inspect", |v| {
        v["items"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|i| i["id"] == inbox_item_id && i["state"] == "delivered")
        })
    })
    .await;

    // Merged composite view contains relay + inbox + direct state consistently.
    let composite = execute(dir_a.path(), "file-transfer.inspect", json!({}))
        .await
        .unwrap();
    assert_eq!(composite["assistantRelay"]["state"], "available");
    assert!(composite["inbox"]["configured"].is_boolean());
    assert!(composite["cloud"]["configured"].is_boolean());
    assert!(
        composite["inbox"]["id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );

    cancel_svc.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), svc_a).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), svc_b).await;
    shutdown(dir_a.path()).await.unwrap();
    shutdown(dir_b.path()).await.unwrap();
}

// ---- 5. Corrupt state preservation, item cancellation & concurrent modification safety ---------

#[tokio::test]
async fn corrupted_files_preserved_and_concurrent_updates_do_not_lose_writes() {
    let corrupt_dir = TempDir::new("corrupt");
    std::fs::write(corrupt_dir.join("preferences.json"), "{broken").unwrap();
    register_overrides(
        corrupt_dir.path(),
        TransferOverrides {
            secret_store: Some(memory_secret_store() as Arc<dyn SecretStore>),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        execute(corrupt_dir.path(), "file-transfer.inspect", json!({}))
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(corrupt_dir.join("preferences.json")).unwrap(),
        "{broken"
    );
    shutdown(corrupt_dir.path()).await.unwrap();

    // Concurrent assistant sends, draft updates, cloud preference changes, and cancellation.
    let dir = TempDir::new("concurrent");
    register_overrides(
        dir.path(),
        TransferOverrides {
            secret_store: Some(memory_secret_store() as Arc<dyn SecretStore>),
            local_addresses: Some(vec!["127.0.0.1".into()]),
            ..Default::default()
        },
    )
    .unwrap();
    let _ = execute(dir.path(), "file-transfer.assistant.inspect", json!({}))
        .await
        .unwrap();

    let mut handles = Vec::new();
    for i in 0..8 {
        let p = dir.path().to_path_buf();
        handles.push(tokio::spawn(async move {
            execute(
                &p,
                "file-transfer.assistant.send",
                json!({ "text": format!("concurrent-msg-{i}") }),
            )
            .await
            .unwrap()
        }));
    }
    let draft_p = dir.path().to_path_buf();
    handles.push(tokio::spawn(async move {
        execute(
            &draft_p,
            "file-transfer.assistant.preferences.update",
            json!({ "draftText": "kept-draft" }),
        )
        .await
        .unwrap()
    }));
    let cloud_p = dir.path().to_path_buf();
    handles.push(tokio::spawn(async move {
        execute(
            &cloud_p,
            "file-transfer.cloud.accounts.preferences",
            json!({ "mode": "publicRelay" }),
        )
        .await
        .unwrap()
    }));

    let mut sent_ids = Vec::new();
    for h in handles {
        let val = h.await.unwrap();
        if let Some(arr) = val.get("itemIds").and_then(Value::as_array) {
            for id in arr {
                sent_ids.push(id.as_str().unwrap().to_string());
            }
        }
    }
    assert_eq!(sent_ids.len(), 8);

    // Cancel one item and confirm it persists as cancelled without affecting siblings.
    let cancelled = execute(
        dir.path(),
        "file-transfer.assistant.cancel",
        json!({ "itemId": sent_ids[0] }),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["cancelled"], true);

    let after = execute(dir.path(), "file-transfer.assistant.inspect", json!({}))
        .await
        .unwrap();
    assert_eq!(after["items"].as_array().unwrap().len(), 8);
    let cancelled_item = after["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == sent_ids[0])
        .unwrap();
    assert_eq!(cancelled_item["state"], "cancelled");

    let prefs = execute(
        dir.path(),
        "file-transfer.assistant.preferences.inspect",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(prefs["draftText"], "kept-draft");

    let accts = execute(
        dir.path(),
        "file-transfer.cloud.accounts.inspect",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(accts["preferences"]["mode"], "publicRelay");
    assert!(!dir.join("secrets.json").exists());

    shutdown(dir.path()).await.unwrap();
}
