use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use mpt_file_transfer::assistant::{
    AssistantDraft, AssistantIdentity, AssistantItem, AssistantItemKind, AssistantItemState,
    AssistantReceipt, AssistantStore, PROV_DIRECT_SHARED, PROV_PAIRED_INBOX, conversations,
    has_local_content, open_target,
};
use mpt_file_transfer::authorization::ReceiveAuthorization;
use mpt_file_transfer::codes::{
    CloudConnection, LinkPayload, Pairing, PublicInboxIdentity, PublicInboxPairing,
};
use mpt_file_transfer::discovery::{
    CandidateSource, DeviceDiscovery, DiscoveredDevice, DiscoveryCandidate, DiscoveryOptions,
    DiscoverySource, HelloIdentityProbe, IdentityProbe, IdentityProbeResult, IdentityProbeStatus,
    LanPacket, LanReplyLimiter, new_lan_nonce, parse_tailscale_status,
};
use mpt_file_transfer::encoding::{
    base64_url_decode, base64_url_encode, format_rfc3339_ms, new_uuid_n, now_rfc3339,
    parse_rfc3339_ms, percent_decode_strict, percent_encode_unreserved,
};
use mpt_file_transfer::files::{
    commit_file, is_allowed_device_address, is_lan_address, is_private_direct_address,
    is_tail_address, order_local_addresses, sweep_partials, validate_device_id, validate_file_name,
};
use mpt_file_transfer::hooks::{
    BoxFuture, CloudFile, CloudHook, DownloadsHook, ExternalHooks, NetworkHook, PublicRoomGrant,
    RelayHook, RelaySyncSummary,
};
use mpt_file_transfer::redact::redact_log;
use mpt_file_transfer::storage::{PublishQueue, TransferStore};
use mpt_file_transfer::url_policy::validate_webdav_url;
use mpt_file_transfer::webdrop::{
    WebDropClock, WebDropServer, build_content_disposition, is_private_lan_ipv4, is_tailscale_ipv4,
};
use mpt_file_transfer::wire::{
    DirectReceiver, FILE_VERSION, HELLO_KIND, HELLO_VERSION, HelloReply, HelloRequest, Offer,
    PROBE_VERSION, ProbeReply, ReceiverCallbacks, ReceiverConfig, Reply, probe_peer,
    read_json_frame, send_file, write_json_frame,
};
use mpt_file_transfer::{COMMANDS, execute, list_commands, register_hooks, run, shutdown};

const TEST_KEY: &str = "integration-pairing-key-0123456789";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let unique = new_uuid_n().unwrap_or_else(|_| "0123456789abcdef0123456789abcdef".to_string());
        let path = std::env::temp_dir().join(format!("mpt-ft-{prefix}-{}", &unique[..12]));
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

fn deterministic_bytes(len: usize) -> Vec<u8> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect()
}

struct LoopbackNetwork {
    local_addr: String,
    listen_port: u16,
    peer_ports: Mutex<HashMap<String, u16>>,
}

impl LoopbackNetwork {
    fn new(local_addr: &str, listen_port: u16) -> Arc<Self> {
        Arc::new(Self {
            local_addr: local_addr.to_string(),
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
    fail: AtomicBool,
    published: Mutex<Vec<(PathBuf, Vec<u8>)>>,
}

impl DownloadsHook for RecordingDownloads {
    fn publish<'a>(
        &'a self,
        path: &'a Path,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
        Box::pin(async move {
            let bytes = std::fs::read(path)?;
            self.published
                .lock()
                .unwrap()
                .push((path.to_path_buf(), bytes));
            if self.fail.load(Ordering::SeqCst) {
                anyhow::bail!("系统下载目录不可用");
            }
            let _ = std::fs::remove_file(path);
            Ok(Some(format!("content://downloads/{}", path.file_name().unwrap().to_string_lossy())))
        })
    }
}

struct FakeClock {
    now_ms: AtomicI64,
    notify: Arc<Notify>,
}

impl FakeClock {
    fn new(iso: &str) -> Arc<Self> {
        Arc::new(Self {
            now_ms: AtomicI64::new(parse_rfc3339_ms(iso).unwrap()),
            notify: Arc::new(Notify::new()),
        })
    }

    fn advance(&self, delta: Duration) {
        self.now_ms
            .fetch_add(delta.as_millis() as i64, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

impl WebDropClock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    fn is_fake(&self) -> bool {
        true
    }

    fn notify(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.notify))
    }
}

struct MockRelayHook {
    sync_calls: AtomicI64,
    grant_token: String,
}

impl RelayHook for MockRelayHook {
    fn sync_assistant<'a>(
        &'a self,
        _identity: AssistantIdentity,
        _conversation_key: String,
        _custom_cloud: Option<CloudConnection>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<RelaySyncSummary>> {
        Box::pin(async move {
            self.sync_calls.fetch_add(1, Ordering::SeqCst);
            Ok(RelaySyncSummary {
                published: 1,
                failed: 0,
                received: 0,
                downloaded: 0,
                receipts_written: 0,
                receipts_read: 0,
                has_more: false,
                message: "mock synced".to_string(),
                reachable: true,
                verified_members: vec![("member-1".to_string(), "Member One".to_string())],
            })
        })
    }

    fn ensure_local<'a>(
        &'a self,
        _identity: AssistantIdentity,
        _conversation_key: String,
        _custom_cloud: Option<CloudConnection>,
        _item_id: String,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn authorize_public_room<'a>(
        &'a self,
        _device_id: String,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<PublicRoomGrant>> {
        let token = self.grant_token.clone();
        Box::pin(async move {
            Ok(PublicRoomGrant {
                conversation_id: "public-room-1".to_string(),
                token,
            })
        })
    }
}

struct MockCloudHook;

impl CloudHook for MockCloudHook {
    fn check_connection<'a>(
        &'a self,
        _conn: CloudConnection,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn list<'a>(
        &'a self,
        _conn: CloudConnection,
        _recipient: String,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Vec<CloudFile>>> {
        Box::pin(async move {
            Ok(vec![CloudFile {
                version: 1,
                id: "0123456789abcdef0123456789abcdef".to_string(),
                name: "cloud.txt".to_string(),
                size: 5,
                sender: "pc-remote".to_string(),
                created_at: now_rfc3339(),
            }])
        })
    }

    fn upload<'a>(
        &'a self,
        _conn: CloudConnection,
        path: PathBuf,
        _recipient: String,
        sender: String,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<CloudFile>> {
        Box::pin(async move {
            let size = std::fs::metadata(&path)?.len() as i64;
            Ok(CloudFile {
                version: 1,
                id: new_uuid_n()?,
                name: path.file_name().unwrap().to_string_lossy().to_string(),
                size,
                sender,
                created_at: now_rfc3339(),
            })
        })
    }

    fn download<'a>(
        &'a self,
        _conn: CloudConnection,
        _recipient: String,
        file: CloudFile,
        directory: PathBuf,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<PathBuf>> {
        Box::pin(async move {
            std::fs::create_dir_all(&directory)?;
            let out = directory.join(&file.name);
            std::fs::write(&out, b"hello")?;
            Ok(out)
        })
    }

    fn openlist_start<'a>(
        &'a self,
        _listen_address: String,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Value>> {
        Box::pin(async move { Ok(json!({ "adminUrl": "http://127.0.0.1:15244", "password": "pw" })) })
    }

    fn openlist_stop<'a>(&'a self, _cancel: CancellationToken) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn openlist_connect<'a>(
        &'a self,
        _url: String,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Value>> {
        Box::pin(async move { Ok(json!({ "connected": true })) })
    }

    fn cloud_account_command<'a>(
        &'a self,
        subcommand: String,
        _args: Value,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Value>> {
        Box::pin(async move { Ok(json!({ "handled": subcommand })) })
    }
}

async fn http_raw(port: u16, request: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect webdrop");
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http header separator");
    let headers = String::from_utf8_lossy(&raw[..sep]).to_string();
    let first_line = headers.lines().next().unwrap_or("");
    let status: u16 = first_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = raw[sep + 4..].to_vec();
    (status, headers, body)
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

// ---- 1. Command catalog & redaction ------------------------------------------------------------

#[test]
fn command_catalog_matches_all_52_legacy_commands() {
    assert_eq!(list_commands().len(), 52);
    assert_eq!(COMMANDS.len(), 52);
    for expected in [
        "file-transfer.inspect",
        "file-transfer.configure",
        "file-transfer.pairing",
        "file-transfer.pair.preview",
        "file-transfer.pair.import",
        "file-transfer.peer.check",
        "file-transfer.peers.remove",
        "file-transfer.receive.start",
        "file-transfer.receive.stop",
        "file-transfer.send.direct",
        "file-transfer.send.cloud",
        "file-transfer.cloud.list",
        "file-transfer.cloud.download",
        "file-transfer.cloud.check",
        "file-transfer.cloud.export",
        "file-transfer.cloud.import",
        "file-transfer.cancel",
        "file-transfer.openlist.start",
        "file-transfer.openlist.connect",
        "file-transfer.openlist.stop",
        "file-transfer.assistant.inspect",
        "file-transfer.assistant.send",
        "file-transfer.assistant.sync",
        "file-transfer.assistant.retry",
        "file-transfer.assistant.cancel",
        "file-transfer.assistant.open",
        "file-transfer.assistant.devices",
        "file-transfer.assistant.receive.respond",
        "file-transfer.assistant.link.export",
        "file-transfer.assistant.link.preview",
        "file-transfer.assistant.link.import",
        "file-transfer.assistant.storage.inspect",
        "file-transfer.assistant.storage.clean",
        "file-transfer.assistant.public.join",
        "file-transfer.assistant.public.leave",
        "file-transfer.assistant.public.private",
        "file-transfer.assistant.preferences.inspect",
        "file-transfer.assistant.preferences.update",
        "file-transfer.cloud.accounts.inspect",
        "file-transfer.cloud.accounts.authorize.begin",
        "file-transfer.cloud.accounts.authorize.status",
        "file-transfer.cloud.accounts.authorize.cancel",
        "file-transfer.cloud.accounts.authorize.complete",
        "file-transfer.cloud.accounts.default",
        "file-transfer.cloud.accounts.pause",
        "file-transfer.cloud.accounts.disconnect",
        "file-transfer.cloud.accounts.folders",
        "file-transfer.cloud.accounts.directory",
        "file-transfer.cloud.accounts.preferences",
        "file-transfer.drop.create",
        "file-transfer.drop.list",
        "file-transfer.drop.revoke",
    ] {
        assert!(list_commands().contains(&expected), "missing {expected}");
    }
}

#[test]
fn redactor_hides_secrets_and_links_while_keeping_ordinary_text() {
    let cases = [
        (r#"{"adminPassword":"hunter2"}"#, "hunter2"),
        (r#"{"relayPassword":"hunter2"}"#, "hunter2"),
        (r#"{"peerToken":"hunter2"}"#, "hunter2"),
        (r#"{"password":123456}"#, "123456"),
        ("adminPassword=hunter2", "hunter2"),
        ("relayPassword: hunter2", "hunter2"),
        ("openlistAdminPassword = hunter2", "hunter2"),
        ("X-Auth-Token: hunter2", "hunter2"),
        ("X-Api-Key=hunter2", "hunter2"),
        ("refresh_token=hunter2", "hunter2"),
        ("Authorization: Bearer hunter2", "hunter2"),
        ("password: hunter2", "hunter2"),
    ];
    for (input, secret) in cases {
        let out = redact_log(input);
        assert!(!out.contains(secret), "{input} -> {out}");
    }

    assert!(redact_log("发送给 pc-1234 完成").contains("pc-1234"));
    assert!(redact_log("Content-Length: 4096").contains("4096"));
    assert!(redact_log("path=/home/user/Downloads/MPT").contains("/home/user/Downloads/MPT"));

    let mixed = r#"{"code":"mpt://pair/abc_123-ABC","password":"secret\"value","name":"My phone"}"#;
    let out = redact_log(mixed);
    assert!(!out.contains("abc_123-ABC"));
    assert!(!out.contains("secret"));
    assert!(out.contains("My phone"));
}

// ---- 2. Encoding, URL policy, IP & file validation ---------------------------------------------

#[test]
fn encoding_and_timestamps_roundtrip() {
    let sample = b"hello \xff\x00\xfe world!";
    let b64 = base64_url_encode(sample);
    assert!(!b64.contains('='));
    assert_eq!(base64_url_decode(&b64).unwrap(), sample);

    let encoded = percent_encode_unreserved("智能终端-报告 (1).pptx");
    assert_eq!(
        percent_decode_strict(&encoded).unwrap(),
        "智能终端-报告 (1).pptx"
    );
    assert!(percent_decode_strict("%ZZ").is_err());

    let iso = "2026-11-26T12:34:56.789Z";
    let ms = parse_rfc3339_ms(iso).unwrap();
    assert_eq!(format_rfc3339_ms(ms), iso);
    assert!(parse_rfc3339_ms("2026-11-26T20:34:56.789+08:00").unwrap() == ms);
}

#[test]
fn ip_and_url_policies_enforce_private_boundaries() {
    assert!(is_tail_address(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
    assert!(is_tail_address(IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254))));
    assert!(!is_tail_address(IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))));
    assert!(is_tail_address(IpAddr::V6(
        "fd7a:115c:a1e0::1".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(is_lan_address("192.168.1.42".parse().unwrap()));
    assert!(!is_lan_address("8.8.8.8".parse().unwrap()));
    assert!(!is_private_direct_address("8.8.8.8".parse().unwrap()));
    assert!(is_private_direct_address("::ffff:100.64.0.9".parse().unwrap()));
    assert!(!is_allowed_device_address("169.254.1.2".parse().unwrap()));
    assert!(is_allowed_device_address("127.0.0.1".parse().unwrap()));

    let ordered = order_local_addresses([
        "192.168.1.10".parse().unwrap(),
        "127.0.0.1".parse().unwrap(),
        "fd7a:115c:a1e0::5".parse().unwrap(),
        "100.70.1.2".parse().unwrap(),
        "169.254.1.1".parse().unwrap(),
    ]);
    assert_eq!(ordered, vec!["100.70.1.2", "192.168.1.10", "fd7a:115c:a1e0::5"]);

    for bad in [
        "http://example.org/dav",
        "http://192.168.0.1/dav",
        "https://user:password@example.org/dav",
        "https://example.org/dav?password=secret",
    ] {
        assert!(validate_webdav_url(bad).is_err(), "expected reject: {bad}");
    }
    assert!(validate_webdav_url("https://dav.example.org/mpt/").is_ok());
    assert!(validate_webdav_url("http://100.64.0.5:15244/dav/").is_ok());
    assert!(validate_webdav_url("http://127.0.0.1:15244/dav/").is_ok());
    assert!(validate_webdav_url("http://mpt-relay.tail.lixinrui000.cn/dav/").is_ok());
}

#[test]
fn file_commit_and_sweep_preserve_existing_files() {
    assert!(validate_file_name("../escape").is_err());
    assert!(validate_file_name("CON.txt").is_err());
    assert!(validate_file_name("trail.").is_err());
    assert!(validate_device_id("pc-abc_123").is_ok());
    assert!(validate_device_id("bad id!").is_err());

    let dir = TempDir::new("commit");
    let first_tmp = dir.join("first.part");
    let second_tmp = dir.join("second.part");
    let out_dir = dir.join("saved");
    std::fs::write(&first_tmp, b"first").unwrap();
    std::fs::write(&second_tmp, b"second").unwrap();

    let first = commit_file(&first_tmp, &out_dir, "报告.pdf").unwrap();
    let second = commit_file(&second_tmp, &out_dir, "报告.pdf").unwrap();
    assert_eq!(first.file_name().unwrap().to_str().unwrap(), "报告.pdf");
    assert_eq!(second.file_name().unwrap().to_str().unwrap(), "报告 (1).pdf");
    assert_eq!(std::fs::read(&first).unwrap(), b"first");
    assert_eq!(std::fs::read(&second).unwrap(), b"second");

    let sweep_dir = dir.join("sweep");
    std::fs::create_dir_all(&sweep_dir).unwrap();
    std::fs::write(sweep_dir.join(".mpt-1.part"), b"a").unwrap();
    std::fs::write(sweep_dir.join(".mpt-2.part"), b"b").unwrap();
    std::fs::write(sweep_dir.join(".mpt-keep.txt"), b"c").unwrap();
    assert_eq!(sweep_partials(&sweep_dir), 2);
    assert!(sweep_dir.join(".mpt-keep.txt").exists());
}

// ---- 3. Cross-version pairing / link / cloud / inbox codes -------------------------------------

#[test]
fn pairing_cloud_inbox_and_legacy_link_codes_roundtrip() {
    let inbox = PublicInboxIdentity::create_new(None).unwrap();
    assert!(format!("{inbox:?}").contains("<hidden>"));
    let inbox_code = inbox.pairing().encode().unwrap();
    assert_eq!(
        PublicInboxPairing::try_parse(&inbox_code).unwrap(),
        inbox.pairing()
    );

    let pairing = Pairing {
        device_id: "phone-1".to_string(),
        name: "My Phone".to_string(),
        address: "100.64.0.10".to_string(),
        token: TEST_KEY.to_string(),
        inbox: Some(inbox.pairing()),
    };
    let pair_code = pairing.encode().unwrap();
    let decoded = Pairing::decode(&pair_code).unwrap();
    assert_eq!(decoded.device_id, "phone-1");
    assert_eq!(decoded.inbox, Some(inbox.pairing()));

    // Public IP in pairing code must be rejected.
    let bad_pair = Pairing {
        address: "8.8.8.8".to_string(),
        ..pairing.clone()
    }
    .encode()
    .unwrap();
    assert!(Pairing::decode(&bad_pair).is_err());

    let cloud = CloudConnection {
        url: "https://dav.example.org/mpt/".to_string(),
        username: "u".to_string(),
        password: "secret".to_string(),
    };
    let cloud_code = cloud.encode().unwrap();
    assert_eq!(CloudConnection::decode(&cloud_code).unwrap(), cloud);

    // Cross-version legacy `mpt://link/` fixture produced by older C# builds.
    let key_hex = "a".repeat(64);
    let legacy_json = json!({
        "version": 1,
        "conversationId": "self-12345678",
        "key": key_hex,
        "deviceId": "pc-old",
        "name": "Legacy PC",
        "address": "100.64.0.2",
        "port": 47165,
        "platform": "windows",
        "cloud": cloud_code,
    });
    let legacy_code = format!(
        "mpt://link/{}",
        base64_url_encode(&serde_json::to_vec(&legacy_json).unwrap())
    );
    let link = LinkPayload::decode(&legacy_code).unwrap();
    assert_eq!(link.conversation_id, "self-12345678");
    assert_eq!(link.device_id, "pc-old");
    assert!(link.cloud.is_some());

    // Cross-prefix guidance errors.
    assert!(Pairing::decode(&link.encode().unwrap()).is_err());
    assert!(LinkPayload::decode(&pair_code).is_err());
    assert!(LinkPayload::decode(&cloud_code).is_err());
}

// ---- 4. Direct TCP v1 / v2 / v3 loopback parity ------------------------------------------------

#[tokio::test]
async fn direct_transfer_v1_publishes_before_ack_and_handles_collisions() {
    let dir = TempDir::new("direct-v1");
    let source = dir.join("中文 hello.txt");
    let bytes = deterministic_bytes(524_301);
    std::fs::write(&source, &bytes).unwrap();
    let target = dir.join("inbox");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("中文 hello.txt"), b"keep").unwrap();

    let published = Arc::new(AtomicBool::new(false));
    let pub_flag = Arc::clone(&published);
    let expected = bytes.clone();
    let receiver = DirectReceiver::start(
        ReceiverConfig {
            address: "127.0.0.1".to_string(),
            port: 0,
            token: TEST_KEY.to_string(),
            directory: target.clone(),
            maximum_bytes: 1_000_000,
            sweep_partials: true,
            device_id: "rx-1".to_string(),
            device_name: "Receiver".to_string(),
            platform: "linux".to_string(),
            authorization: None,
            callbacks: ReceiverCallbacks {
                publish: Some(Arc::new(move |path, _| {
                    let pub_flag = Arc::clone(&pub_flag);
                    let expected = expected.clone();
                    Box::pin(async move {
                        assert_eq!(std::fs::read(path)?, expected);
                        pub_flag.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                })),
                ..Default::default()
            },
        },
        None,
    )
    .unwrap();

    let saved_name = send_file(
        "127.0.0.1",
        receiver.port(),
        TEST_KEY,
        &source,
        "",
        CancellationToken::new(),
        |_, _| {},
    )
    .await
    .unwrap();
    assert!(published.load(Ordering::SeqCst));
    assert_eq!(saved_name, "中文 hello (1).txt");
    assert_eq!(std::fs::read(target.join("中文 hello.txt")).unwrap(), b"keep");
    receiver.stop().await;
}

#[tokio::test]
async fn direct_receiver_rejects_bad_offers_garbage_and_publish_failures_without_stopping() {
    let dir = TempDir::new("direct-reject");
    let target = dir.join("inbox");
    let fail_publish = Arc::new(AtomicBool::new(true));
    let fp = Arc::clone(&fail_publish);

    let receiver = DirectReceiver::start(
        ReceiverConfig {
            address: "127.0.0.1".to_string(),
            port: 0,
            token: TEST_KEY.to_string(),
            directory: target.clone(),
            maximum_bytes: 1024,
            sweep_partials: true,
            device_id: "rx-2".to_string(),
            device_name: "Receiver 2".to_string(),
            platform: "windows".to_string(),
            authorization: None,
            callbacks: ReceiverCallbacks {
                publish: Some(Arc::new(move |_, _| {
                    let fp = Arc::clone(&fp);
                    Box::pin(async move {
                        if fp.load(Ordering::SeqCst) {
                            anyhow::bail!("系统下载目录不可用");
                        }
                        Ok(())
                    })
                })),
                ..Default::default()
            },
        },
        None,
    )
    .unwrap();
    let port = receiver.port();

    for (key, name, size) in [
        ("wrong-key", "fine.txt", 1),
        (TEST_KEY, "../escape", 1),
        (TEST_KEY, "fine.txt", 1025),
        (TEST_KEY, "fine.txt", -1),
    ] {
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        write_json_frame(
            &mut client,
            &Offer {
                version: FILE_VERSION,
                token: key.to_string(),
                name: name.to_string(),
                size,
                device_id: None,
            },
        )
        .await
        .unwrap();
        let reply: Reply = read_json_frame(&mut client).await.unwrap();
        assert!(!reply.ok);
    }

    // Malformed huge handshake length must return Reply(false) and leave receiver alive.
    {
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client.write_all(&[0x7f, 0xff, 0xff, 0xff]).await.unwrap();
        let reply: Reply = read_json_frame(&mut client).await.unwrap();
        assert!(!reply.ok);
    }

    // Publish failure NACKs sender and keeps private file intact.
    let src = dir.join("publish-fails.txt");
    std::fs::write(&src, b"publish-fails").unwrap();
    let err = send_file(
        "127.0.0.1",
        port,
        TEST_KEY,
        &src,
        "tx-1",
        CancellationToken::new(),
        |_, _| {},
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("系统下载目录不可用"));
    assert_eq!(
        std::fs::read(target.join("publish-fails.txt")).unwrap(),
        b"publish-fails"
    );

    // Retry succeeds once publish recovers and writes collision-safe copy.
    fail_publish.store(false, Ordering::SeqCst);
    let second = send_file(
        "127.0.0.1",
        port,
        TEST_KEY,
        &src,
        "tx-1",
        CancellationToken::new(),
        |_, _| {},
    )
    .await
    .unwrap();
    assert_eq!(second, "publish-fails (1).txt");

    // Partial disconnect removes temp file and allows next transfer.
    {
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        write_json_frame(
            &mut client,
            &Offer {
                version: FILE_VERSION,
                token: TEST_KEY.to_string(),
                name: "interrupted.txt".to_string(),
                size: 100,
                device_id: None,
            },
        )
        .await
        .unwrap();
        let admitted: Reply = read_json_frame(&mut client).await.unwrap();
        assert!(admitted.ok);
        client.write_all(&[1, 2, 3, 4, 5]).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!target.join("interrupted.txt").exists());
    receiver.stop().await;
}

#[tokio::test]
async fn cross_version_v2_probe_and_v3_hello_work_on_loopback() {
    let dir = TempDir::new("probe-hello");
    let receiver = DirectReceiver::start(
        ReceiverConfig {
            address: "127.0.0.1".to_string(),
            port: 0,
            token: TEST_KEY.to_string(),
            directory: dir.join("inbox"),
            maximum_bytes: 1024,
            sweep_partials: true,
            device_id: "rx-real".to_string(),
            device_name: "Real Box".to_string(),
            platform: "macos".to_string(),
            authorization: None,
            callbacks: ReceiverCallbacks::default(),
        },
        None,
    )
    .unwrap();

    // Verified v2 probe.
    let ok_probe = probe_peer(
        "127.0.0.1",
        receiver.port(),
        TEST_KEY,
        "rx-real",
        "tx-1",
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(ok_probe.reachable && ok_probe.verified);
    assert_eq!(ok_probe.name, "Real Box");

    // Wrong-key v2 probe must NOT leak deviceId or name.
    let bad_probe = probe_peer(
        "127.0.0.1",
        receiver.port(),
        "wrong-token-01234567890123456789",
        "rx-real",
        "tx-1",
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(bad_probe.reachable && !bad_probe.verified);
    assert!(bad_probe.device_id.is_empty());

    // v3 hello probe (unauthenticated).
    let probe = HelloIdentityProbe::new(DiscoveryOptions::default());
    let cand = DiscoveryCandidate {
        device: DiscoveredDevice {
            device_id: "rx-real".to_string(),
            name: "Expected".to_string(),
            address: "127.0.0.1".to_string(),
            port: receiver.port(),
            platform: "macos".to_string(),
        },
        paired: true,
        source: DiscoverySource::Known,
        rank: 0,
    };
    let hello = probe.probe(&cand, CancellationToken::new()).await;
    assert_eq!(hello.status, IdentityProbeStatus::Available);

    let mismatch_cand = DiscoveryCandidate {
        device: DiscoveredDevice {
            device_id: "someone-else".to_string(),
            ..cand.device.clone()
        },
        ..cand
    };
    let mismatch = probe.probe(&mismatch_cand, CancellationToken::new()).await;
    assert_eq!(mismatch.status, IdentityProbeStatus::IdentityMismatch);
    receiver.stop().await;

    // Legacy v0.1.0 receiver replying to v2 probe with v1 Reply shape (no deviceId).
    let legacy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let legacy_port = legacy_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = legacy_listener.accept().await.unwrap();
        let _: Offer = read_json_frame(&mut sock).await.unwrap();
        assert_eq!(PROBE_VERSION, 2);
        let legacy_reply = json!({ "ok": true, "message": "legacy ready" });
        write_json_frame(&mut sock, &legacy_reply).await.unwrap();
    });
    let legacy_probe = probe_peer(
        "127.0.0.1",
        legacy_port,
        TEST_KEY,
        "rx-legacy",
        "tx-1",
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(legacy_probe.reachable && !legacy_probe.verified);

    // Direct raw v3 Hello frame check.
    let hello_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hello_port = hello_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = hello_listener.accept().await.unwrap();
        let req: HelloRequest = read_json_frame(&mut sock).await.unwrap();
        assert_eq!(req.version, HELLO_VERSION);
        assert_eq!(req.kind, HELLO_KIND);
        write_json_frame(
            &mut sock,
            &HelloReply {
                ok: true,
                device_id: Some("d1".to_string()),
                name: Some("D1".to_string()),
                address: Some("127.0.0.1".to_string()),
                port: hello_port,
                platform: Some("linux".to_string()),
                message: None,
            },
        )
        .await
        .unwrap();
    });
    let raw_reply: ProbeReply = {
        let mut s = TcpStream::connect(("127.0.0.1", hello_port)).await.unwrap();
        write_json_frame(
            &mut s,
            &HelloRequest {
                version: HELLO_VERSION,
                kind: HELLO_KIND.to_string(),
            },
        )
        .await
        .unwrap();
        read_json_frame(&mut s).await.unwrap()
    };
    assert!(raw_reply.ok);
    assert_eq!(raw_reply.device_id.as_deref(), Some("d1"));
}

// ---- 5. AssistantStore, TransferStore & PublishQueue -------------------------------------------

#[tokio::test]
async fn stores_preserve_corrupt_files_and_recover_restart_state() {
    let dir = TempDir::new("stores");
    let history_path = dir.join("history.json");
    std::fs::write(&history_path, "{broken").unwrap();
    let ts = TransferStore::new(dir.path());
    assert!(ts.load().is_err());
    assert_eq!(std::fs::read_to_string(&history_path).unwrap(), "{broken");

    let pub_path = dir.join("publish-pending.json");
    std::fs::write(&pub_path, "not-json").unwrap();
    let pq = PublishQueue::new(dir.path());
    assert!(pq.load().await.is_err());
    assert_eq!(std::fs::read_to_string(&pub_path).unwrap(), "not-json");

    let assist_dir = dir.join("assistant");
    std::fs::create_dir_all(&assist_dir).unwrap();
    let assist_path = assist_dir.join("assistant.json");
    std::fs::write(&assist_path, "{bad").unwrap();
    let ast = AssistantStore::new(&assist_dir);
    assert!(ast.load().await.is_err());
    assert_eq!(std::fs::read_to_string(&assist_path).unwrap(), "{bad");
}

#[tokio::test]
async fn assistant_store_atomic_rollback_dedupe_cleanup_and_no_50_cap() {
    let dir = TempDir::new("assistant-store");
    let me = AssistantIdentity {
        device_id: "desktop-1".to_string(),
        name: "Desktop".to_string(),
        conversation_id: "conv-1".to_string(),
    };
    let store = AssistantStore::new(&dir.join("assistant"));

    // Atomic batch rollback when second attachment is missing.
    let present = dir.join("present.bin");
    std::fs::write(&present, b"present").unwrap();
    let err = store
        .enqueue(
            &me,
            &AssistantDraft {
                text: Some("caption".to_string()),
                paths: vec![
                    present.to_string_lossy().to_string(),
                    dir.join("missing.bin").to_string_lossy().to_string(),
                ],
                target_device_id: None,
            },
        )
        .await;
    assert!(err.is_err());
    assert!(store.load().await.unwrap().items.is_empty());

    // Duplicate filenames get independent ids and payload directories.
    let one_dir = dir.join("one");
    let two_dir = dir.join("two");
    std::fs::create_dir_all(&one_dir).unwrap();
    std::fs::create_dir_all(&two_dir).unwrap();
    let p1 = one_dir.join("照片.png");
    let p2 = two_dir.join("照片.png");
    std::fs::write(&p1, b"first-image").unwrap();
    std::fs::write(&p2, b"second-image-longer").unwrap();
    let items = store
        .enqueue(
            &me,
            &AssistantDraft {
                text: Some("混合发送".to_string()),
                paths: vec![
                    p1.to_string_lossy().to_string(),
                    p2.to_string_lossy().to_string(),
                ],
                target_device_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[1].kind, AssistantItemKind::Image);
    assert_ne!(items[1].id, items[2].id);
    assert_eq!(
        std::fs::read(store.get_payload_path(&items[1]).unwrap().unwrap()).unwrap(),
        b"first-image"
    );
    assert_eq!(
        std::fs::read(store.get_payload_path(&items[2]).unwrap().unwrap()).unwrap(),
        b"second-image-longer"
    );

    // Manifest hides local metadata.
    let manifest_json = serde_json::to_string(&items[1].to_manifest()).unwrap();
    assert!(!manifest_json.contains("localPath"));
    assert!(!manifest_json.contains("receipts"));
    assert!(!manifest_json.contains("state"));

    // Never trimmed to 50 records.
    for i in 0..55 {
        store
            .enqueue(
                &me,
                &AssistantDraft {
                    text: Some(format!("msg-{i}")),
                    paths: Vec::new(),
                    target_device_id: None,
                },
            )
            .await
            .unwrap();
    }
    let reloaded = AssistantStore::new(&dir.join("assistant")).load().await.unwrap();
    assert_eq!(reloaded.items.len(), 58);

    // Cancel refused once receipt exists.
    let mut confirmed = AssistantItem {
        id: new_uuid_n().unwrap(),
        kind: AssistantItemKind::File,
        text: None,
        name: Some("c.bin".to_string()),
        size: 1,
        created_at: now_rfc3339(),
        sender_device_id: "phone-1".to_string(),
        sender_name: "Phone".to_string(),
        target_device_id: Some("desktop-1".to_string()),
        conversation_id: None,
        provenance: Some(PROV_PAIRED_INBOX.to_string()),
        source_relay: None,
        deposit_routes: Vec::new(),
        shared_storage: None,
        shared_request_checked_at: None,
        shared_request_revision: None,
        state: AssistantItemState::Stored,
        transport_route: None,
        bytes_done: 0,
        local_path: None,
        manual_download_only: false,
        error: None,
        receipts: vec![AssistantReceipt {
            item_id: "x".to_string(),
            device_id: "desktop-1".to_string(),
            device_name: "Desktop".to_string(),
            saved_at: now_rfc3339(),
            bytes: 1,
        }],
        attempts: 0,
        receipt_at: None,
        receipt_checked_at: None,
    };
    let mut st = reloaded;
    st.items.push(confirmed.clone());
    assert!(!st.try_cancel(&confirmed.id));

    // Adopt + storage cleanup preserves outgoing/external and sets manualDownloadOnly.
    let incoming_id = new_uuid_n().unwrap();
    confirmed.id = incoming_id.clone();
    confirmed.receipts.clear();
    let inbox_dir = store.get_inbox_directory(&confirmed).unwrap();
    std::fs::create_dir_all(&inbox_dir).unwrap();
    let inbox_file = inbox_dir.join("c.bin");
    std::fs::write(&inbox_file, b"downloaded").unwrap();
    confirmed.local_path = Some(inbox_file.to_string_lossy().to_string());
    confirmed.size = 10;
    let adopted = store.adopt(&me, confirmed).await.unwrap();
    assert!(has_local_content(&adopted));
    assert!(!open_target(&adopted).needs_download);
    assert_eq!(conversations::key(&adopted, &me.device_id), "device:phone-1");

    let inv = store.inspect_storage().await.unwrap();
    assert_eq!(inv.len(), 1);
    assert_eq!(inv[0].item_id, incoming_id);

    let cleaned = store
        .clean_storage(&[items[1].id.clone(), incoming_id.clone()])
        .await
        .unwrap();
    assert_eq!(cleaned.removed, vec![incoming_id.clone()]);
    assert_eq!(cleaned.errors.len(), 1);
    assert!(store.load().await.unwrap().find(&incoming_id).unwrap().manual_download_only);
    assert!(store.get_payload_path(&items[1]).unwrap().unwrap().exists());

    // Restart recovery maps Sending->Queued and Downloading->Stored.
    store
        .mutate(|s| {
            let mut tx = items[0].clone();
            tx.id = new_uuid_n()?;
            tx.state = AssistantItemState::Sending;
            s.items.push(tx);
            let mut rx = items[1].clone();
            rx.id = new_uuid_n()?;
            rx.state = AssistantItemState::Downloading;
            s.items.push(rx);
            Ok(())
        })
        .await
        .unwrap();
    let after_restart = AssistantStore::new(&dir.join("assistant")).load().await.unwrap();
    let sending_cnt = after_restart
        .items
        .iter()
        .filter(|i| i.state == AssistantItemState::Sending || i.state == AssistantItemState::Downloading)
        .count();
    assert_eq!(sending_cnt, 0);

    // Provenance grouping check.
    let shared_item = AssistantItem {
        id: new_uuid_n().unwrap(),
        kind: AssistantItemKind::Text,
        text: Some("hi".to_string()),
        name: None,
        size: 2,
        created_at: now_rfc3339(),
        sender_device_id: "phone-1".to_string(),
        sender_name: "Phone".to_string(),
        target_device_id: None,
        conversation_id: Some("orig-conv".to_string()),
        provenance: Some(PROV_DIRECT_SHARED.to_string()),
        source_relay: None,
        deposit_routes: Vec::new(),
        shared_storage: None,
        shared_request_checked_at: None,
        shared_request_revision: None,
        state: AssistantItemState::Available,
        transport_route: None,
        bytes_done: 2,
        local_path: None,
        manual_download_only: false,
        error: None,
        receipts: Vec::new(),
        attempts: 0,
        receipt_at: None,
        receipt_checked_at: None,
    };
    assert_eq!(conversations::key(&shared_item, "desktop-1"), "shared:orig-conv");
}

// ---- 6. End-to-end execute(), run(), hooks & loopback first-contact ----------------------------

#[tokio::test]
async fn execute_first_contact_pairing_preferences_and_hooks_end_to_end() {
    let dir_a = TempDir::new("rt-a");
    let dir_b = TempDir::new("rt-b");
    let net_a = LoopbackNetwork::new("127.0.0.1", 0);
    let net_b = LoopbackNetwork::new("127.0.0.1", 0);
    let downloads_b = Arc::new(RecordingDownloads {
        fail: AtomicBool::new(false),
        published: Mutex::new(Vec::new()),
    });

    register_hooks(
        dir_a.path(),
        ExternalHooks {
            network: Some(Arc::clone(&net_a) as Arc<dyn NetworkHook>),
            ..Default::default()
        },
    )
    .unwrap();
    register_hooks(
        dir_b.path(),
        ExternalHooks {
            network: Some(Arc::clone(&net_b) as Arc<dyn NetworkHook>),
            downloads: Some(Arc::clone(&downloads_b) as Arc<dyn DownloadsHook>),
            ..Default::default()
        },
    )
    .unwrap();

    // Initialization auto-starts receive when not explicitly disabled by preference.
    let inspect_a = execute(dir_a.path(), "file-transfer.inspect", json!({})).await.unwrap();
    assert_eq!(inspect_a["tailnetListener"], true);
    assert_eq!(inspect_a["receiving"], true);
    let stopped_a = execute(dir_a.path(), "file-transfer.receive.stop", json!({})).await.unwrap();
    assert_eq!(stopped_a["receiving"], false);
    let id_a = inspect_a["localDeviceId"].as_str().unwrap().to_string();
    assert!(!id_a.is_empty());

    let inspect_b = execute(dir_b.path(), "file-transfer.inspect", json!({})).await.unwrap();
    let id_b = inspect_b["localDeviceId"].as_str().unwrap().to_string();

    // Self-import rejected; unknown command rejected.
    let pair_a = execute(dir_a.path(), "file-transfer.pairing", json!({})).await.unwrap();
    assert!(
        execute(
            dir_a.path(),
            "file-transfer.pair.import",
            json!({ "code": pair_a["code"] })
        )
        .await
        .is_err()
    );
    assert!(execute(dir_a.path(), "file-transfer.nonexistent", json!({})).await.is_err());

    // Start B receiver via `run()`.
    let cancel_b = CancellationToken::new();
    let root_b = dir_b.path().to_path_buf();
    let cancel_b_task = cancel_b.clone();
    let svc_b = tokio::spawn(async move {
        run(root_b, "file-transfer.receive".to_string(), cancel_b_task).await
    });

    let b_started = wait_for_json(dir_b.path(), "file-transfer.assistant.inspect", |v| {
        v["receivingDetails"]["tailnetListener"] == true
    })
    .await;
    assert_eq!(b_started["receiving"], true);

    // Discover actual bound port via a dedicated pairing probe? In our test setup we pass port=0
    // so let's read the bound port from a second runtime config helper using explicit ephemeral port.
    cancel_b.cancel();
    svc_b.await.unwrap().unwrap();
    shutdown(dir_b.path()).await.unwrap();

    // Re-bind B on a reserved free loopback port so A knows the exact port.
    let free_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let net_b2 = LoopbackNetwork::new("127.0.0.1", free_port);
    net_a.map_peer(&id_b, free_port);
    register_hooks(
        dir_b.path(),
        ExternalHooks {
            network: Some(Arc::clone(&net_b2) as Arc<dyn NetworkHook>),
            downloads: Some(Arc::clone(&downloads_b) as Arc<dyn DownloadsHook>),
            ..Default::default()
        },
    )
    .unwrap();
    let start_b = execute(dir_b.path(), "file-transfer.receive.start", json!({}))
        .await
        .unwrap();
    assert_eq!(start_b["tailnetListener"], true);

    // Pair A with B and check peer online!
    let pair_b = execute(dir_b.path(), "file-transfer.pairing", json!({})).await.unwrap();
    let preview = execute(
        dir_a.path(),
        "file-transfer.pair.preview",
        json!({ "code": pair_b["code"] }),
    )
    .await
    .unwrap();
    assert_eq!(preview["deviceId"], id_b);
    execute(
        dir_a.path(),
        "file-transfer.pair.import",
        json!({ "code": pair_b["code"] }),
    )
    .await
    .unwrap();
    let check = execute(
        dir_a.path(),
        "file-transfer.peer.check",
        json!({ "deviceId": id_b }),
    )
    .await
    .unwrap();
    assert_eq!(check["state"], "online");
    assert_eq!(check["supportsControl"], false);

    // Paired A -> B delivers directly without a first-contact prompt and records receipt.
    let payload = dir_a.join("测试 report.pdf");
    std::fs::write(&payload, b"original attachment contents").unwrap();
    let sent_paired = execute(
        dir_a.path(),
        "file-transfer.assistant.send",
        json!({
            "paths": [payload.to_string_lossy()],
            "targetDeviceId": id_b,
        }),
    )
    .await
    .unwrap();
    assert_eq!(sent_paired["accepted"], true);
    let sent_paired_id = sent_paired["itemIds"][0].as_str().unwrap().to_string();

    let delivered_a = wait_for_json(dir_a.path(), "file-transfer.assistant.inspect", |v| {
        v["items"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|i| i["id"] == sent_paired_id && i["state"] == "delivered")
        })
    })
    .await;
    let delivered_item = delivered_a["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == sent_paired_id)
        .unwrap();
    assert_eq!(delivered_item["receipts"].as_array().unwrap().len(), 1);
    assert!(!downloads_b.published.lock().unwrap().is_empty());

    // Unpaired first-contact C -> B (C knows B's address in preferences.json, no pairing secret)
    // holds the connection in B's pendingRequests until accepted, and remember=false stays one-time.
    let dir_c = TempDir::new("rt-c");
    let net_c = LoopbackNetwork::new("127.0.0.1", 0);
    net_c.map_peer(&id_b, free_port);
    std::fs::write(
        dir_c.join("preferences.json"),
        serde_json::to_vec(&json!({
            "deviceId": "phone-c",
            "listenAddress": "127.0.0.1",
            "receiveDirectory": dir_c.join("incoming"),
            "peers": [{ "deviceId": id_b, "name": "Receiver B", "address": "127.0.0.1" }]
        }))
        .unwrap(),
    )
    .unwrap();
    register_hooks(
        dir_c.path(),
        ExternalHooks {
            network: Some(Arc::clone(&net_c) as Arc<dyn NetworkHook>),
            ..Default::default()
        },
    )
    .unwrap();

    let first_contact_file = dir_c.join("first-contact.txt");
    std::fs::write(&first_contact_file, b"first contact payload").unwrap();
    let sent_c = execute(
        dir_c.path(),
        "file-transfer.assistant.send",
        json!({
            "paths": [first_contact_file.to_string_lossy()],
            "targetDeviceId": id_b,
        }),
    )
    .await
    .unwrap();
    let sent_c_id = sent_c["itemIds"][0].as_str().unwrap().to_string();

    let pending_snap = wait_for_json(dir_b.path(), "file-transfer.assistant.inspect", |v| {
        v["pendingRequests"].as_array().is_some_and(|a| a.len() == 1)
    })
    .await;
    let req_id = pending_snap["pendingRequests"][0]["requestId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!pending_snap["pendingRequests"].to_string().contains("token"));
    assert_eq!(pending_snap["pendingRequests"][0]["deviceId"], "phone-c");

    let accepted = execute(
        dir_b.path(),
        "file-transfer.assistant.receive.respond",
        json!({ "requestId": req_id, "accept": true, "remember": false }),
    )
    .await
    .unwrap();
    assert_eq!(accepted["accepted"], true);
    assert_eq!(accepted["remembered"], false);

    wait_for_json(dir_c.path(), "file-transfer.assistant.inspect", |v| {
        v["items"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|i| i["id"] == sent_c_id && i["state"] == "delivered")
        })
    })
    .await;
    shutdown(dir_c.path()).await.unwrap();

    // Preferences update / missing attachments / explicit null clear.
    let prefs = execute(
        dir_a.path(),
        "file-transfer.assistant.preferences.update",
        json!({
            "draftText": "unfinished",
            "attachmentPaths": [
                payload.to_string_lossy(),
                dir_a.join("gone.txt").to_string_lossy(),
            ],
        }),
    )
    .await
    .unwrap();
    assert_eq!(prefs["draftText"], "unfinished");
    assert_eq!(prefs["attachmentPaths"].as_array().unwrap().len(), 1);
    assert_eq!(prefs["missingAttachments"].as_array().unwrap().len(), 1);
    let cleared = execute(
        dir_a.path(),
        "file-transfer.assistant.preferences.update",
        json!({ "draftText": null, "attachmentPaths": null }),
    )
    .await
    .unwrap();
    assert!(cleared["draftText"].is_null());
    assert!(cleared["attachmentPaths"].as_array().unwrap().is_empty());

    // Safe hooks: without cloud/relay hooks, excluded commands fail honestly.
    assert!(execute(dir_a.path(), "file-transfer.cloud.list", json!({})).await.is_err());
    assert!(execute(dir_a.path(), "file-transfer.openlist.start", json!({})).await.is_err());
    assert!(execute(dir_a.path(), "file-transfer.assistant.public.join", json!({})).await.is_err());

    // With sibling hooks registered, cloud/relay/public commands delegate cleanly.
    let relay_hook = Arc::new(MockRelayHook {
        sync_calls: AtomicI64::new(0),
        grant_token: "b".repeat(64),
    });
    register_hooks(
        dir_a.path(),
        ExternalHooks {
            network: Some(Arc::clone(&net_a) as Arc<dyn NetworkHook>),
            relay: Some(Arc::clone(&relay_hook) as Arc<dyn RelayHook>),
            cloud: Some(Arc::new(MockCloudHook)),
            ..Default::default()
        },
    )
    .unwrap();
    let sync_res = execute(dir_a.path(), "file-transfer.assistant.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(sync_res["sync"]["published"], 1);
    assert_eq!(relay_hook.sync_calls.load(Ordering::SeqCst), 1);

    let joined = execute(dir_a.path(), "file-transfer.assistant.public.join", json!({}))
        .await
        .unwrap();
    assert_eq!(joined["joined"], true);
    let left = execute(dir_a.path(), "file-transfer.assistant.public.leave", json!({}))
        .await
        .unwrap();
    assert_eq!(left["joined"], false);
    let restored = execute(dir_a.path(), "file-transfer.assistant.public.private", json!({}))
        .await
        .unwrap();
    assert_eq!(restored["joined"], false);

    // Cleanly remove peer and shut down both runtimes.
    let removed = execute(
        dir_a.path(),
        "file-transfer.peers.remove",
        json!({ "deviceId": id_b }),
    )
    .await
    .unwrap();
    assert_eq!(removed["peers"], 0);

    shutdown(dir_a.path()).await.unwrap();
    shutdown(dir_b.path()).await.unwrap();
}

// ---- 7. WebDrop HTTP/1.1 & execute("file-transfer.drop.*") -------------------------------------

#[tokio::test]
async fn webdrop_serves_html_head_ranges_revoke_ttl_and_idle_autostop() {
    assert!(is_tailscale_ipv4("100.64.0.1".parse().unwrap()));
    assert!(!is_tailscale_ipv4("100.128.0.1".parse().unwrap()));
    assert!(is_private_lan_ipv4("192.168.1.42".parse().unwrap()));
    assert!(!is_private_lan_ipv4("8.8.8.8".parse().unwrap()));

    let dir = TempDir::new("webdrop");
    let chinese_name = "智能终端操作系统的跨层研究实践-李新锐-高校论坛.pptx";
    let file_path = dir.join(chinese_name);
    let payload = deterministic_bytes(200_000);
    std::fs::write(&file_path, &payload).unwrap();

    let clock = FakeClock::new("2026-11-26T12:00:00.000Z");
    let server = WebDropServer::new(
        0,
        Arc::clone(&clock) as Arc<dyn WebDropClock>,
        Duration::from_secs(10),
        Some(Arc::new(|| vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])),
    );

    let drop = server
        .create_drop(&file_path, Some(Duration::from_secs(60)), 1)
        .unwrap();
    assert!(drop.id.starts_with("drop-") && drop.id.len() == 13);
    let port = server.port();

    // Landing page HTML escaping + download link.
    let (status, headers, body) = http_raw(
        port,
        &format!("GET /d/{} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", drop.token),
    )
    .await;
    assert_eq!(status, 200);
    assert!(headers.to_ascii_lowercase().contains("text/html"));
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains(chinese_name));
    assert!(html.contains(&format!("/d/{}/download", drop.token)));

    // HEAD does NOT consume maxDownloads=1.
    let (h_status, h_headers, h_body) = http_raw(
        port,
        &format!("HEAD /d/{}/download HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", drop.token),
    )
    .await;
    assert_eq!(h_status, 200);
    assert!(h_body.is_empty());
    let disp = build_content_disposition(chinese_name);
    assert!(h_headers.contains(&disp));
    assert!(h_headers.contains("filename=\"download.pptx\""));

    // Byte range request before consuming? Wait: GET Range DOES count as a download, so test Range
    // on a separate unlimited drop.
    let unlimited = server
        .create_drop(&file_path, Some(Duration::from_secs(60)), 0)
        .unwrap();
    let (r_status, r_headers, r_body) = http_raw(
        port,
        &format!(
            "GET /d/{}/download HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-99\r\n\r\n",
            unlimited.token
        ),
    )
    .await;
    assert_eq!(r_status, 206);
    assert!(r_headers.contains("Content-Range: bytes 0-99/200000"));
    assert_eq!(r_body, &payload[..100]);

    let (s_status, _, s_body) = http_raw(
        port,
        &format!(
            "GET /d/{}/download HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=-10\r\n\r\n",
            unlimited.token
        ),
    )
    .await;
    assert_eq!(s_status, 206);
    assert_eq!(s_body, &payload[payload.len() - 10..]);

    let (bad_range, _, _) = http_raw(
        port,
        &format!(
            "GET /d/{}/download HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=999999-\r\n\r\n",
            unlimited.token
        ),
    )
    .await;
    assert_eq!(bad_range, 416);

    // POST -> 405, unknown -> 404.
    let (post_status, _, _) = http_raw(
        port,
        &format!("POST /d/{}/download HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", unlimited.token),
    )
    .await;
    assert_eq!(post_status, 405);
    let (nf_status, _, _) = http_raw(
        port,
        "GET /d/aaaaaaaaaaaaaaaaaaaaaa HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert_eq!(nf_status, 404);

    // Single-use drop: first GET succeeds with exact bytes, second GET returns 410.
    let (g1, _, g1_body) = http_raw(
        port,
        &format!("GET /d/{}/download HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", drop.token),
    )
    .await;
    assert_eq!(g1, 200);
    assert_eq!(g1_body, payload);
    let (g2, _, _) = http_raw(
        port,
        &format!("GET /d/{}/download HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", drop.token),
    )
    .await;
    assert_eq!(g2, 410);

    // TTL expiry + idle grace auto-stops listener.
    clock.advance(Duration::from_secs(61));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (exp_status, _, _) = http_raw(
        port,
        &format!("GET /d/{}/download HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", unlimited.token),
    )
    .await;
    assert_eq!(exp_status, 410);
    clock.advance(Duration::from_secs(15));
    let mut stopped = false;
    for _ in 0..40 {
        if !server.is_listening() {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(stopped);
    server.dispose();

    // execute() wrapper commands.
    let rt_dir = TempDir::new("drop-cmd");
    let created = execute(
        rt_dir.path(),
        "file-transfer.drop.create",
        json!({ "path": file_path.to_string_lossy(), "ttlSeconds": 300, "maxDownloads": 2 }),
    )
    .await
    .unwrap();
    let drop_id = created["id"].as_str().unwrap().to_string();
    let listed = execute(rt_dir.path(), "file-transfer.drop.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["listening"], true);
    assert_eq!(listed["drops"].as_array().unwrap().len(), 1);
    let revoked = execute(
        rt_dir.path(),
        "file-transfer.drop.revoke",
        json!({ "id": drop_id }),
    )
    .await
    .unwrap();
    assert_eq!(revoked["revoked"], true);
    let revoked_again = execute(
        rt_dir.path(),
        "file-transfer.drop.revoke",
        json!({ "id": drop_id }),
    )
    .await
    .unwrap();
    assert_eq!(revoked_again["revoked"], false);
    shutdown(rt_dir.path()).await.unwrap();
}

// ---- 8. Discovery, LAN protocol, rate limiter & Tailscale status parser ------------------------

struct StaticSource {
    candidates: Vec<DiscoveryCandidate>,
}

impl CandidateSource for StaticSource {
    fn name(&self) -> &str {
        "static"
    }

    fn collect<'a>(
        &'a self,
        _known: &'a [DiscoveredDevice],
        _options: &'a DiscoveryOptions,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, (Vec<DiscoveryCandidate>, Vec<String>, bool)> {
        let out = self.candidates.clone();
        Box::pin(async move { (out, Vec::new(), true) })
    }
}

struct MockProbe;

impl IdentityProbe for MockProbe {
    fn probe<'a>(
        &'a self,
        candidate: &'a DiscoveryCandidate,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, IdentityProbeResult> {
        let dev = candidate.device.clone();
        Box::pin(async move {
            IdentityProbeResult {
                status: IdentityProbeStatus::Available,
                device: DiscoveredDevice {
                    device_id: if dev.device_id.is_empty() {
                        "discovered-1".to_string()
                    } else {
                        dev.device_id
                    },
                    name: dev.name,
                    address: dev.address,
                    port: dev.port,
                    platform: dev.platform,
                },
                message: "ok".to_string(),
            }
        })
    }
}

#[tokio::test]
async fn discovery_lan_protocol_limiter_and_tailscale_parser_work() {
    let local = DiscoveredDevice {
        device_id: "pc-1".to_string(),
        name: "My PC".to_string(),
        address: "100.64.0.1".to_string(),
        port: 47165,
        platform: "windows".to_string(),
    };
    let nonce = new_lan_nonce().unwrap();
    let encoded = LanPacket::who_is(&local, &nonce).encode().unwrap();
    assert!(LanPacket::try_decode(&encoded, "8.8.8.8".parse().unwrap()).is_err());
    let decoded = LanPacket::try_decode(&encoded, "192.168.1.5".parse().unwrap()).unwrap();
    assert_eq!(decoded.device_id, "pc-1");
    assert_eq!(decoded.nonce, nonce);

    let limiter = LanReplyLimiter::new(Duration::from_secs(1), 2);
    let ip1: IpAddr = "192.168.1.10".parse().unwrap();
    assert!(limiter.try_accept(ip1, 1000));
    assert!(!limiter.try_accept(ip1, 1500));
    assert!(limiter.try_accept(ip1, 2000));

    let ts = parse_tailscale_status(
        r#"{
            "BackendState": "Running",
            "Peer": {
                "a": { "ID": "n1", "HostName": "laptop", "DNSName": "laptop.ts.net.", "OS": "macOS", "TailscaleIPs": ["100.64.0.2"], "Online": true, "Active": false, "ShareeNode": false },
                "b": { "ID": "n2", "HostName": "stranger", "TailscaleIPs": ["100.64.0.3"], "Online": true, "ShareeNode": true }
            }
        }"#,
    )
    .unwrap();
    assert!(ts.running());
    assert_eq!(ts.peers.len(), 1);
    assert_eq!(ts.peers[0].host_name, "laptop");

    let auth = ReceiveAuthorization::default();
    let req = auth.request(
        "peer-a",
        "127.0.0.1",
        "Peer A",
        vec!["a.txt".to_string()],
        "127.0.0.1",
        Some(TEST_KEY.to_string()),
        &["item-1".to_string()],
    );
    let req_dup = auth.request(
        "peer-a",
        "127.0.0.1",
        "Peer A",
        vec!["a.txt".to_string()],
        "127.0.0.1",
        None,
        &["item-1".to_string()],
    );
    assert_eq!(req.request_id, req_dup.request_id);
    assert!(auth.respond(&req.request_id, true).is_some());
    assert!(auth.is_approved("peer-a", "127.0.0.1", "item-1"));
    assert!(!auth.is_approved("peer-a", "127.0.0.2", "item-1"));
    assert!(!auth.is_approved("peer-a", "127.0.0.1", "item-2"));

    let disc = DeviceDiscovery::new(
        DiscoveryOptions {
            local_device: Some(local),
            ..Default::default()
        },
        Some(vec![Arc::new(StaticSource {
            candidates: vec![
                DiscoveryCandidate {
                    device: DiscoveredDevice {
                        device_id: String::new(),
                        name: "Public Bad".to_string(),
                        address: "8.8.8.8".to_string(),
                        port: 47165,
                        platform: "linux".to_string(),
                    },
                    paired: false,
                    source: DiscoverySource::Tailscale,
                    rank: 2,
                },
                DiscoveryCandidate {
                    device: DiscoveredDevice {
                        device_id: String::new(),
                        name: "LAN Peer".to_string(),
                        address: "192.168.1.9".to_string(),
                        port: 47165,
                        platform: "windows".to_string(),
                    },
                    paired: false,
                    source: DiscoverySource::Lan,
                    rank: 1,
                },
            ],
        })]),
        Some(Arc::new(MockProbe)),
    );
    let report = disc.discover(&[], CancellationToken::new()).await.unwrap();
    assert_eq!(report.devices.len(), 1);
    assert_eq!(report.devices[0].device.address, "192.168.1.9");
}
