use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use mpt_ddns::config::{DdnsConfig, encode_form_body};
use mpt_ddns::{
    AdapterAddress, AdapterProvider, DdnsEndpoints, DdnsRuntime, NetworkAdapter, UpdateOptions,
    execute_with, parse_strict_ipv4, run_with, select_adapter_ipv4,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mpt-ddns-test-{prefix}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct PanicAdapters;

impl AdapterProvider for PanicAdapters {
    fn list_adapters(&self) -> Result<Vec<NetworkAdapter>> {
        bail!("adapter lookup must not be called")
    }
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    _task: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let req_log = Arc::clone(&requests);
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let req_log = Arc::clone(&req_log);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let Some((path, body)) = read_http_request(&mut stream).await else {
                        return;
                    };
                    req_log.lock().unwrap().push((path.clone(), body.clone()));
                    let (status, resp_body) = handler(&path, &body);
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        404 => "Not Found",
                        _ => "Internal Server Error",
                    };
                    let header = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(resp_body.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            requests,
            _task: task,
        }
    }

    async fn start_stalled() -> (
        String,
        Arc<tokio::sync::Notify>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let release = Arc::new(tokio::sync::Notify::new());
        let release_bg = Arc::clone(&release);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let wait = Arc::clone(&release_bg);
                tokio::spawn(async move {
                    let _ = read_http_request(&mut stream).await;
                    wait.notified().await;
                });
            }
        });
        (format!("http://{addr}"), release, task)
    }

    fn captured(&self) -> Vec<(String, String)> {
        self.requests.lock().unwrap().clone()
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let path = request_line.split_whitespace().nth(1)?.to_string();
    let content_length = lines
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body =
        String::from_utf8_lossy(&buf[header_end..buf.len().min(header_end + content_length)])
            .to_string();
    Some((path, body))
}

fn write_config(root: &std::path::Path, value: &Value) -> PathBuf {
    let dir = root.join("ddns");
    std::fs::create_dir_all(&dir).expect("create ddns dir");
    let path = dir.join("ddns-config.json");
    std::fs::write(&path, serde_json::to_vec_pretty(value).unwrap()).expect("write config");
    path
}

fn test_runtime(dnspod_url: String, ip_urls: Vec<String>, timeout: Duration) -> DdnsRuntime {
    DdnsRuntime {
        client: reqwest::Client::builder().use_rustls_tls().build().unwrap(),
        endpoints: DdnsEndpoints {
            dnspod_base_url: dnspod_url,
            ip_endpoints: ip_urls,
            public_ip_timeout: timeout,
            dnspod_timeout: timeout,
        },
        adapters: Arc::new(PanicAdapters),
    }
}

fn base_config() -> Value {
    json!({
        "schemaVersion": 1,
        "provider": "tencent-dnspod",
        "enabled": true,
        "clearSameNameRecords": false,
        "secretId": "123456",
        "secretToken": "super-secret-token-value",
        "ipSource": "internet",
        "adapterDescription": "Test NIC",
        "mainDomain": "example.test",
        "subDomain": "home",
        "checkIntervalMinutes": 1,
        "ttlSeconds": 600,
        "dataRoot": ""
    })
}

#[test]
fn strict_ipv4_validation_rejects_bad_inputs() {
    for invalid in [
        "999.1.2.3",
        "127.1",
        "::1",
        "error response",
        "",
        "01.2.3.4",
    ] {
        assert!(
            parse_strict_ipv4(invalid).is_err(),
            "expected '{invalid}' to be rejected"
        );
    }
    assert_eq!(
        parse_strict_ipv4(" 192.0.2.50 ").unwrap(),
        Ipv4Addr::new(192, 0, 2, 50)
    );
}

#[test]
fn adapter_selection_filters_down_link_local_loopback_and_well_known() {
    let adapters = vec![
        NetworkAdapter {
            name: "Ethernet".to_string(),
            description: "Test NIC".to_string(),
            is_up: false,
            interface_index: 3,
            addresses: vec![AdapterAddress {
                ip: Ipv4Addr::new(192, 0, 2, 10),
                is_well_known: false,
            }],
        },
        NetworkAdapter {
            name: "Ethernet 2".to_string(),
            description: "Test NIC".to_string(),
            is_up: true,
            interface_index: 17,
            addresses: vec![
                AdapterAddress {
                    ip: Ipv4Addr::new(169, 254, 1, 2),
                    is_well_known: false,
                },
                AdapterAddress {
                    ip: Ipv4Addr::new(127, 0, 0, 1),
                    is_well_known: false,
                },
                AdapterAddress {
                    ip: Ipv4Addr::new(192, 0, 2, 99),
                    is_well_known: true,
                },
                AdapterAddress {
                    ip: Ipv4Addr::new(192, 0, 2, 17),
                    is_well_known: false,
                },
            ],
        },
    ];

    let selected = select_adapter_ipv4(&adapters, "test nic").expect("select ip");
    assert_eq!(selected, "192.0.2.17");
    assert!(select_adapter_ipv4(&adapters, "missing").is_err());
    assert!(select_adapter_ipv4(&adapters, "   ").is_err());
}

#[test]
fn form_encoding_handles_utf8_and_reserved_chars() {
    let encoded = encode_form_body(&[
        ("login_token", "123456,abc+def/="),
        ("record_line", "默认"),
        ("value", "192.0.2.1"),
    ]);
    assert_eq!(
        encoded,
        "login_token=123456%2Cabc%2Bdef%2F%3D&record_line=%E9%BB%98%E8%AE%A4&value=192.0.2.1"
    );
}

#[test]
fn config_debug_and_redact_never_expose_secrets() {
    let cfg: DdnsConfig = serde_json::from_value(base_config()).unwrap();
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("123456"));
    assert!(!dbg.contains("super-secret-token-value"));
    assert!(dbg.contains("<redacted>"));

    let leaked =
        "failed with login_token=123456,super-secret-token-value and super-secret-token-value";
    let redacted = cfg.redact(leaked);
    assert!(!redacted.contains("super-secret-token-value"));
    assert!(!redacted.contains("123456"));

    // Short numeric secret_id substrings outside credential fields must NOT be globally replaced.
    let benign = "Record.Modify failed for record_id=123456 on port 123456";
    assert_eq!(cfg.redact(benign), benign);
    assert!(!cfg.redact("secret_id=123456").contains("123456"));
}

#[tokio::test]
async fn invalid_override_ip_rejected_before_dnspod_api_calls() {
    let tmp = TempDir::new("invalid-ip");
    write_config(&tmp.path, &base_config());
    let server =
        MockServer::start(|_, _| (200, r#"{"status":{"code":"1"},"records":[]}"#.into())).await;
    let runtime = test_runtime(server.base_url.clone(), vec![], Duration::from_secs(2));

    for invalid in ["999.1.2.3", "127.1", "::1", "error response"] {
        let err = execute_with(
            &tmp.path,
            "update",
            json!({ "overrideIp": invalid }),
            &runtime,
        )
        .await
        .expect_err("invalid overrideIp must fail");
        assert!(
            err.to_string()
                .contains(&format!("Invalid IPv4 address: {invalid}")),
            "unexpected error: {err}"
        );
    }

    assert!(
        server.captured().is_empty(),
        "DNSPod API must not be called"
    );
}

#[tokio::test]
async fn malformed_ip_response_falls_through_to_second_endpoint() {
    let tmp = TempDir::new("ip-fallback");
    write_config(&tmp.path, &base_config());
    let bad = MockServer::start(|_, _| (200, "<html>login</html>".to_string())).await;
    let good = MockServer::start(|_, _| (200, "192.0.2.50\n".to_string())).await;
    let dnspod = MockServer::start(|path, _| match path {
        "/Record.List" => (200, r#"{"status":{"code":"10","message":"empty"}}"#.into()),
        "/Record.Create" => (
            200,
            r#"{"status":{"code":"1","message":"ok"},"record":{"id":"9001"}}"#.into(),
        ),
        _ => (404, "{}".into()),
    })
    .await;

    let runtime = test_runtime(
        dnspod.base_url.clone(),
        vec![bad.base_url.clone(), good.base_url.clone()],
        Duration::from_secs(2),
    );
    let result = execute_with(&tmp.path, "update", json!({}), &runtime)
        .await
        .expect("update should succeed via second endpoint");
    assert_eq!(result["wanIp"], "192.0.2.50");
    assert_eq!(result["recordId"], "9001");
    assert_eq!(result["updated"], true);
    assert_eq!(result["message"], "created home.example.test -> 192.0.2.50");

    let calls: Vec<_> = dnspod.captured().into_iter().map(|(p, _)| p).collect();
    assert_eq!(calls, vec!["/Record.List", "/Record.Create"]);
}

#[tokio::test]
async fn dnspod_code_10_only_allowed_for_record_list() {
    let tmp = TempDir::new("code-10");
    write_config(&tmp.path, &base_config());
    let dnspod = MockServer::start(|path, _| match path {
        "/Record.List" => (
            200,
            r#"{"status":{"code":"1","message":"ok"},"records":[{"id":"42","value":"192.0.2.1"}]}"#
                .into(),
        ),
        "/Record.Modify" => (200, r#"{"status":{"code":"10","message":"empty"}}"#.into()),
        _ => (404, "{}".into()),
    })
    .await;
    let runtime = test_runtime(dnspod.base_url.clone(), vec![], Duration::from_secs(2));

    let err = execute_with(
        &tmp.path,
        "update",
        json!({ "overrideIp": "192.0.2.99" }),
        &runtime,
    )
    .await
    .expect_err("code 10 must fail Record.Modify");
    assert!(err.to_string().contains("code 10"));
}

#[tokio::test]
async fn duplicate_records_preserved_when_unchanged_and_cleaned_only_on_write() {
    let tmp = TempDir::new("dup-safety");
    let mut cfg = base_config();
    cfg["clearSameNameRecords"] = json!(true);
    write_config(&tmp.path, &cfg);

    let dnspod = MockServer::start(|path, _| match path {
        "/Record.List" => (
            200,
            r#"{"status":{"code":"1","message":"ok"},"records":[{"id":"1","value":"192.0.2.1"},{"id":"2","value":"192.0.2.2"}]}"#.into(),
        ),
        "/Record.Modify" => (200, r#"{"status":{"code":"1","message":"ok"}}"#.into()),
        "/Record.Remove" => (200, r#"{"status":{"code":"1","message":"ok"}}"#.into()),
        _ => (404, "{}".into()),
    })
    .await;
    let runtime = test_runtime(dnspod.base_url.clone(), vec![], Duration::from_secs(2));

    // Unchanged IP matches second record -> no write and NO Record.Remove!
    let unchanged = execute_with(
        &tmp.path,
        "update",
        json!({ "overrideIp": "192.0.2.2" }),
        &runtime,
    )
    .await
    .unwrap();
    assert_eq!(unchanged["updated"], false);
    assert_eq!(unchanged["recordId"], "2");
    assert_eq!(
        dnspod
            .captured()
            .iter()
            .map(|(p, _)| p.as_str())
            .collect::<Vec<_>>(),
        vec!["/Record.List"]
    );

    // Forced write updates preferred record 2 and deletes duplicate record 1 (not 2).
    let forced = execute_with(
        &tmp.path,
        "update",
        json!({ "overrideIp": "192.0.2.2", "force": true }),
        &runtime,
    )
    .await
    .unwrap();
    assert_eq!(forced["updated"], true);
    assert_eq!(forced["recordId"], "2");

    let all_calls = dnspod.captured();
    assert_eq!(
        all_calls[1..]
            .iter()
            .map(|(p, _)| p.as_str())
            .collect::<Vec<_>>(),
        vec!["/Record.List", "/Record.Modify", "/Record.Remove"]
    );
    assert!(
        all_calls[3].1.contains("record_id=1"),
        "must remove non-primary id 1"
    );
    assert!(!all_calls[3].1.contains("record_id=2"));
}

#[tokio::test]
async fn status_list_dry_run_and_disabled_semantics() {
    let tmp = TempDir::new("modes");
    let runtime = test_runtime("http://127.0.0.1:9".into(), vec![], Duration::from_secs(1));

    // Unconfigured status does not error.
    let uncfg = execute_with(&tmp.path, "status", json!({}), &runtime)
        .await
        .unwrap();
    assert_eq!(uncfg["configured"], false);

    // Valid config, no run yet.
    write_config(&tmp.path, &base_config());
    let empty = execute_with(&tmp.path, "status", json!({}), &runtime)
        .await
        .unwrap();
    assert_eq!(empty["message"], "No update has run yet.");

    // List and dryRun are strictly read-only.
    let dnspod = MockServer::start(|path, _| match path {
        "/Record.List" => (
            200,
            r#"{"status":{"code":"1","message":"ok"},"records":[{"id":"7","value":"192.0.2.7"}]}"#
                .into(),
        ),
        _ => (
            500,
            r#"{"status":{"code":"9","message":"unexpected write"}}"#.into(),
        ),
    })
    .await;
    let runtime = test_runtime(dnspod.base_url.clone(), vec![], Duration::from_secs(2));
    let listed = execute_with(&tmp.path, "ddns.list", json!({}), &runtime)
        .await
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);

    let dry = execute_with(
        &tmp.path,
        "update",
        json!({ "overrideIp": "192.0.2.8", "dryRun": true }),
        &runtime,
    )
    .await
    .unwrap();
    assert_eq!(dry["updated"], false);
    assert!(dry["message"].as_str().unwrap().starts_with("dry-run:"));
    assert!(!tmp.path.join("ddns").join("ddns-state.json").exists());

    // Disabled config skips update without HTTP.
    let mut disabled_cfg = base_config();
    disabled_cfg["enabled"] = json!(false);
    write_config(&tmp.path, &disabled_cfg);
    let skipped = execute_with(
        &tmp.path,
        "update",
        json!({ "overrideIp": "192.0.2.9" }),
        &runtime,
    )
    .await
    .unwrap();
    assert_eq!(skipped["skipped"], true);
    assert_eq!(skipped["updated"], false);
    assert_eq!(dnspod.captured().len(), 2);

    // Watch rejected in execute; unknown commands rejected.
    assert!(
        execute_with(&tmp.path, "watch", json!({}), &runtime)
            .await
            .is_err()
    );
    assert!(
        execute_with(&tmp.path, "bogus", json!({}), &runtime)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn stalled_http_requests_hit_absolute_deadline() {
    let (url, release, task) = MockServer::start_stalled().await;
    let runtime = test_runtime(url.clone(), vec![url], Duration::from_millis(200));
    let cfg: DdnsConfig = serde_json::from_value(base_config()).unwrap();

    let ip_err = mpt_ddns::service::get_wan_ip(&cfg, &UpdateOptions::default(), &runtime, None)
        .await
        .expect_err("stalled IP endpoint must fail");
    assert!(ip_err.to_string().contains("Unable to determine public IP"));

    let api_err = mpt_ddns::service::invoke_dnspod_api("Record.List", &[], &cfg, &runtime, None)
        .await
        .expect_err("stalled DNSPod request must time out");
    assert!(api_err.to_string().contains("timed out"));

    release.notify_waiters();
    task.abort();
}

#[tokio::test]
async fn run_rejects_unknown_unit_and_cancels_cleanly_while_redacting_errors() {
    let tmp = TempDir::new("watch");
    let mut cfg = base_config();
    cfg["ipSource"] = json!("adapter");
    cfg["adapterDescription"] = json!("Missing NIC");
    write_config(&tmp.path, &cfg);

    let dnspod = MockServer::start(|_, _| {
        (
            200,
            r#"{"status":{"code":"2","message":"bad token super-secret-token-value"}}"#.into(),
        )
    })
    .await;
    let runtime = test_runtime(dnspod.base_url.clone(), vec![], Duration::from_secs(1));

    // Wrong unit id rejected.
    assert!(
        run_with(
            tmp.path.clone(),
            "wrong.service".into(),
            CancellationToken::new(),
            &runtime
        )
        .await
        .is_err()
    );

    // Watch logs failure and exits promptly on cancel.
    let cancel = CancellationToken::new();
    let cancel_soon = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        cancel_soon.cancel();
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        run_with(tmp.path.clone(), "ddns.service".into(), cancel, &runtime),
    )
    .await
    .expect("watch must cancel promptly")
    .expect("watch must return Ok on cancel");

    let log = std::fs::read_to_string(tmp.path.join("ddns").join("ddns.log")).unwrap_or_default();
    assert!(
        log.contains("ERROR:"),
        "expected watch error in ddns.log: {log}"
    );
    assert!(!log.contains("super-secret-token-value"));

    // Verify DNSPod error redaction directly.
    let parsed_cfg: DdnsConfig = serde_json::from_value(cfg).unwrap();
    let err = mpt_ddns::service::invoke_dnspod_api("Record.List", &[], &parsed_cfg, &runtime, None)
        .await
        .unwrap_err();
    assert!(!err.to_string().contains("super-secret-token-value"));
    assert!(err.to_string().contains("<redacted>"));
}

#[test]
fn compute_backoff_retries_at_configured_interval() {
    use mpt_ddns::compute_backoff;

    let base = Duration::from_secs(60);
    let max = Duration::from_secs(3600);
    assert_eq!(compute_backoff(base, 0, max), Duration::from_secs(60));
    assert_eq!(compute_backoff(base, 1, max), Duration::from_secs(60));
    assert_eq!(compute_backoff(base, 2, max), Duration::from_secs(60));
    assert_eq!(compute_backoff(base, 10, max), Duration::from_secs(60));
    assert_eq!(
        compute_backoff(Duration::from_secs(900), 3, max),
        Duration::from_secs(900)
    );
}

#[test]
fn redaction_covers_percent_encoded_bearer_and_url_userinfo() {
    use mpt_ddns::redact_sensitive;

    let mut cfg: DdnsConfig = serde_json::from_value(base_config()).unwrap();
    cfg.secret_token = "tok+abc/def=123".to_string();
    let encoded_leak =
        "form login_token=123456%2Ctok%2Babc%2Fdef%3D123&format=json and Bearer eyJ.secret.jwt https://alice:s3cr3t@dns.example.test/api";
    let redacted = cfg.redact(encoded_leak);
    assert!(!redacted.contains("tok+abc/def=123"));
    assert!(!redacted.contains("tok%2Babc%2Fdef%3D123"));
    assert!(!redacted.contains("123456"));
    assert!(!redacted.contains("eyJ.secret.jwt"));
    assert!(!redacted.contains("s3cr3t"));
    assert!(redacted.contains("https://<redacted>@dns.example.test/api"));

    let generic = redact_sensitive("error login_token=99,xyz999&api_key=mykey123 password=pw1");
    assert!(!generic.contains("xyz999"));
    assert!(!generic.contains("mykey123"));
    assert!(!generic.contains("pw1"));
}

#[test]
fn adapter_filter_rejects_unspecified_and_any_loopback_address() {
    use mpt_ddns::net::is_usable_adapter_ipv4;

    assert!(!is_usable_adapter_ipv4(Ipv4Addr::new(0, 0, 0, 0), false));
    assert!(!is_usable_adapter_ipv4(Ipv4Addr::new(127, 0, 0, 2), false));
    assert!(!is_usable_adapter_ipv4(Ipv4Addr::new(169, 254, 8, 9), false));
    assert!(!is_usable_adapter_ipv4(Ipv4Addr::new(192, 0, 2, 1), true));
    assert!(is_usable_adapter_ipv4(Ipv4Addr::new(192, 0, 2, 1), false));
}

#[tokio::test]
async fn config_command_returns_non_secret_metadata_and_redacts_bad_config() {
    let tmp = TempDir::new("config-cmd");
    let mut cfg = base_config();
    cfg["dataRoot"] = json!("custom-data");
    let path = write_config(&tmp.path, &cfg);
    // Prefix with UTF-8 BOM to ensure BOM stripping works.
    let raw = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("\u{feff}{raw}")).unwrap();

    let runtime = test_runtime("http://127.0.0.1:9".into(), vec![], Duration::from_secs(1));
    let safe = execute_with(&tmp.path, "ddns.config", json!({}), &runtime)
        .await
        .expect("ddns.config should succeed");
    assert_eq!(safe["configured"], true);
    assert_eq!(safe["hasCredentials"], true);
    assert_eq!(safe["record"], "home.example.test");
    assert!(safe["dataRoot"].as_str().unwrap().ends_with("custom-data"));
    let serialized = safe.to_string();
    assert!(!serialized.contains("123456"));
    assert!(!serialized.contains("super-secret-token-value"));

    // Unknown ipSource falls back to 'adapter' (matching ddns.ps1).
    let mut unknown_src = base_config();
    unknown_src["ipSource"] = json!("satellite");
    write_config(&tmp.path, &unknown_src);
    let fallback_cfg = execute_with(&tmp.path, "ddns.config", json!({}), &runtime)
        .await
        .expect("unknown ipSource should fall back to adapter");
    assert_eq!(fallback_cfg["ipSource"], "adapter");

    // Invalid provider / ttl rejected.
    for (field, bad_val) in [
        ("provider", json!("other-provider")),
        ("ttlSeconds", json!(0)),
    ] {
        let mut bad = base_config();
        bad[field] = bad_val;
        write_config(&tmp.path, &bad);
        assert!(
            execute_with(&tmp.path, "ddns.config", json!({}), &runtime)
                .await
                .is_err(),
            "expected {field} validation failure"
        );
    }

    // Corrupt ddns-state.json does not leak secret if echoed inside error.
    let mut valid = base_config();
    valid["secretToken"] = json!("unique-secret-abc");
    write_config(&tmp.path, &valid);
    std::fs::write(
        tmp.path.join("ddns").join("ddns-state.json"),
        r#"{"message":"bad token unique-secret-abc"}"#,
    )
    .unwrap();
    let status = execute_with(&tmp.path, "status", json!({}), &runtime)
        .await
        .expect("status reads state");
    assert!(!status["message"].as_str().unwrap().contains("unique-secret-abc"));
    assert!(status["message"].as_str().unwrap().contains("<redacted>"));
}

#[tokio::test]
async fn execute_with_cancel_aborts_stalled_request_and_watch_backs_off_then_resets() {
    use mpt_ddns::{WatchOptions, execute_with_cancel, run_with_options};

    let tmp = TempDir::new("backoff-cancel");
    write_config(&tmp.path, &base_config());
    let (stalled_url, release, task) = MockServer::start_stalled().await;
    let stalled_rt = test_runtime(stalled_url, vec![], Duration::from_secs(30));

    let cancel = CancellationToken::new();
    let cancel_soon = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_soon.cancel();
    });
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        execute_with_cancel(&tmp.path, "ddns.list", json!({}), &stalled_rt, Some(&cancel)),
    )
    .await
    .expect("execute_with_cancel must cancel promptly")
    .expect_err("cancelled request returns Err");
    assert!(err.to_string().contains("cancelled"));
    release.notify_waiters();
    task.abort();

    // Watch loop: first two calls fail (backoff 40ms -> 80ms), third succeeds (reset to 0 failures).
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_srv = Arc::clone(&calls);
    let server = MockServer::start(move |path, _| {
        let n = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < 2 {
            return (
                500,
                format!(
                    r#"{{"status":{{"code":"2","message":"fail with super-secret-token-value {}"}}}}"#,
                    "x".repeat(220)
                ),
            );
        }
        match path {
            "/Record.List" => (
                200,
                r#"{"status":{"code":"1","message":"ok"},"records":[{"id":"7","value":"192.0.2.50"}]}"#.into(),
            ),
            _ => (200, r#"{"status":{"code":"1","message":"ok"}}"#.into()),
        }
    })
    .await;
    let mut cfg = base_config();
    cfg["ipSource"] = json!("internet");
    write_config(&tmp.path, &cfg);
    let ip_srv = MockServer::start(|_, _| (200, "192.0.2.50\n".into())).await;
    let runtime = test_runtime(
        server.base_url.clone(),
        vec![ip_srv.base_url.clone()],
        Duration::from_secs(2),
    );
    let hb_path = tmp.path.join("state").join("ddns.service.heartbeat");
    let watch_cancel = CancellationToken::new();
    let opts = WatchOptions {
        min_backoff: Some(Duration::from_millis(40)),
        max_backoff: Duration::from_millis(160),
        heartbeat_path: Some(hb_path.clone()),
    };
    let root = tmp.path.clone();
    let stop = watch_cancel.clone();
    let handle = tokio::spawn(async move {
        run_with_options(root, "ddns.service".into(), stop, &runtime, opts).await
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(hb) = std::fs::read_to_string(&hb_path)
            && hb.contains("status=ok")
            && hb.contains("failures=0")
        {
            assert!(!hb.contains("super-secret-token-value"));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "watch loop did not recover and reset failures"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    watch_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("watch cancels during wait")
        .unwrap()
        .unwrap();
    let log = std::fs::read_to_string(tmp.path.join("ddns").join("ddns.log")).unwrap_or_default();
    assert!(!log.contains("super-secret-token-value"));
}

#[test]
fn write_atomic_handles_concurrent_updates_cleanly() {
    let tmp = TempDir::new("atomic");
    let target = tmp.path.join("ddns-state.json");
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let p = target.clone();
            std::thread::spawn(move || {
                for j in 0..10 {
                    let payload = format!(r#"{{"worker":{i},"iter":{j}}}"#);
                    mpt_ddns::config::write_atomic(&p, payload.as_bytes()).expect("atomic write");
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let final_raw = std::fs::read_to_string(&target).unwrap();
    let parsed: Value = serde_json::from_str(&final_raw).expect("final file must be intact JSON");
    assert!(parsed.get("worker").is_some());
}
