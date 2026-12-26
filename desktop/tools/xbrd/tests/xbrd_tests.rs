use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mpt_xbrd::codex_quota::{
    CodexQuotaSnapshot, CodexQuotaWindow, CodexRunConfig, SessionFreshness, build_codex_snapshot,
    codex_body_rejects_snapshot, detect_session_freshness, format_clock_reset,
    format_duration_reset, parse_app_server_response, parse_session_event, read_from_sessions,
    run_codex_service,
};
use mpt_xbrd::control::{
    CODEX_SOURCE_ID, CODEX_TRIGGER_FILE, CODEX_UNIT_ID, ControlPlane, MEM_SOURCE_ID,
    MEM_TRIGGER_FILE, MEM_UNIT_ID, PublishOutcome, UnitControlClient,
};
use mpt_xbrd::mem::{
    MemRunConfig, MemorySample, build_mem_snapshot, mem_body_rejects_snapshot, run_mem_service,
};
use mpt_xbrd::publisher::{PublisherClient, parse_panel, validate_source_id};
use mpt_xbrd::reset_mail::{QuotaResetMail, detect_reset_changes};
use mpt_xbrd::settings::{ServiceSettings, ServiceSettingsReader, load_tool_settings};
use mpt_xbrd::time_util::{format_iso_utc, unix_secs};
use mpt_xbrd::{ExecuteOverrides, execute_with, run};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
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
            "mpt-xbrd-test-{prefix}-{}-{nanos}",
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

struct MockHttpServer {
    base_url: String,
    requests: Arc<Mutex<Vec<(String, String, String)>>>,
    status_code: Arc<std::sync::atomic::AtomicU16>,
    _task: tokio::task::JoinHandle<()>,
}

impl MockHttpServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str, &str, u16) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let req_log = Arc::clone(&requests);
        let status_code = Arc::new(std::sync::atomic::AtomicU16::new(200));
        let sc = Arc::clone(&status_code);
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let req_log = Arc::clone(&req_log);
                let sc = Arc::clone(&sc);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let Some((method, path, body)) = read_http_request(&mut stream).await else {
                        return;
                    };
                    req_log
                        .lock()
                        .unwrap()
                        .push((method.clone(), path.clone(), body.clone()));
                    let (code, resp_body) =
                        handler(&method, &path, &body, sc.load(Ordering::SeqCst));
                    let reason = match code {
                        200 => "OK",
                        400 => "Bad Request",
                        404 => "Not Found",
                        504 => "Gateway Timeout",
                        _ => "Internal Server Error",
                    };
                    let header = format!(
                        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
            status_code,
            _task: task,
        }
    }

    fn captured(&self) -> Vec<(String, String, String)> {
        self.requests.lock().unwrap().clone()
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buf = Vec::with_capacity(2048);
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
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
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
    Some((method, path, body))
}

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, value.to_string()).unwrap();
}

fn write_degraded_heartbeat(
    tool_data_root: &Path,
    unit_id: &str,
    observed_at: SystemTime,
    interval: i64,
) {
    let hb = json!({
        "unit": unit_id,
        "control": "trigger-file",
        "observedAt": format_iso_utc(observed_at),
        "intervalSeconds": interval,
    });
    write_json(&tool_data_root.join(format!("{unit_id}.heartbeat")), &hb);
}

#[test]
fn settings_explicit_false_wins_over_invalid_siblings_and_malformed_retains_last_good() {
    let tmp = TempDir::new("settings");
    let path = tmp.path.join("settings.json");

    for bad_publisher in [true, false] {
        let defaults = ServiceSettings {
            publisher: "http://environment.invalid".to_string(),
            enabled: true,
            interval_seconds: 300,
        };
        let mut reader = ServiceSettingsReader::new("mem", Some(path.clone()), defaults);
        let obj = if bad_publisher {
            json!({
                "enableMemSource": false,
                "publisherUrl": "not a URL",
                "memIntervalSeconds": 7
            })
        } else {
            json!({
                "enableMemSource": false,
                "publisherUrl": "http://new.invalid",
                "memIntervalSeconds": "invalid"
            })
        };
        write_json(&path, &obj);
        let s = reader.read();
        assert!(!s.enabled);
        assert_eq!(s.publisher, "http://environment.invalid");
        assert_eq!(s.interval_seconds, 300);
    }

    // Valid reload, minimum clamp to 5, trailing slash trimmed.
    let mut reader = ServiceSettingsReader::new(
        "codex",
        Some(path.clone()),
        ServiceSettings {
            publisher: "http://env.invalid".into(),
            enabled: false,
            interval_seconds: 300,
        },
    );
    write_json(
        &path,
        &json!({
            "enableCodexSource": true,
            "publisherUrl": "http://configured.invalid:1234/",
            "codexIntervalSeconds": 1
        }),
    );
    let loaded = reader.read();
    assert!(loaded.enabled);
    assert_eq!(loaded.publisher, "http://configured.invalid:1234");
    assert_eq!(loaded.interval_seconds, 5);

    // Disable, then feed truncated, invalid, userinfo URL, empty, and missing files.
    write_json(
        &path,
        &json!({
            "enableCodexSource": false,
            "publisherUrl": "http://disabled.invalid",
            "codexIntervalSeconds": 13
        }),
    );
    assert!(!reader.read().enabled);

    for bad in [
        r#"{"enable"#,
        r#"{"publisherUrl":"http://wrong.invalid","enableCodexSource":"bad"}"#,
        r#"{"publisherUrl":"http://user:pass@wrong.invalid","enableCodexSource":true}"#,
        r#"{"publisherUrl":"invalid","enableCodexSource":true}"#,
        "{}",
    ] {
        std::fs::write(&path, bad).unwrap();
        let kept = reader.read();
        assert!(!kept.enabled);
        assert_eq!(kept.publisher, "http://disabled.invalid");
        assert_eq!(kept.interval_seconds, 13);
    }

    std::fs::remove_file(&path).unwrap();
    let kept = reader.read();
    assert!(!kept.enabled);
    assert_eq!(kept.publisher, "http://disabled.invalid");

    // Diagnostics never expose routerToken value.
    write_json(
        &path,
        &json!({
            "publisherUrl": "http://example.invalid:8080",
            "routerToken": "super-secret-router-token"
        }),
    );
    let diag = load_tool_settings(&tmp.path, Some(&path)).to_diagnostics_json();
    let diag_str = diag.to_string();
    assert!(!diag_str.contains("super-secret-router-token"));
}

#[test]
fn mem_snapshot_thresholds_and_fields_match_contract() {
    let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let gb = 1024u64 * 1024 * 1024;

    let ok_snap = build_mem_snapshot(
        MemorySample {
            total_phys_bytes: 32 * gb,
            avail_phys_bytes: 20 * gb,
            total_page_file_bytes: 40 * gb,
            avail_page_file_bytes: 16 * gb, // 60%
        },
        now,
    );
    assert_eq!(ok_snap["schema"], "xbrd.source.snapshot.v1");
    assert_eq!(ok_snap["source_id"], "quota.mem");
    assert_eq!(ok_snap["ttl_s"], 300);
    assert_eq!(ok_snap["panel_patch"]["quota"]["mem"]["label"], "MEM");
    assert_eq!(ok_snap["panel_patch"]["quota"]["mem"]["kind"], "simple");
    assert_eq!(ok_snap["panel_patch"]["quota"]["mem"]["left"], "12.0");
    assert_eq!(ok_snap["panel_patch"]["quota"]["mem"]["aux"], "24.0");
    assert_eq!(ok_snap["panel_patch"]["quota"]["mem"]["limit"], "40.0");
    assert_eq!(ok_snap["panel_patch"]["quota"]["mem"]["status"], "OK");
    assert_eq!(ok_snap["revision"], "mem-12.0-24.0-40.0-OK");
    assert_eq!(ok_snap["changed_fields"].as_array().unwrap().len(), 4);

    let warn_snap = build_mem_snapshot(
        MemorySample {
            total_phys_bytes: 16 * gb,
            avail_phys_bytes: 2 * gb,
            total_page_file_bytes: 20 * gb,
            avail_page_file_bytes: 3 * gb, // 85%
        },
        now,
    );
    assert_eq!(warn_snap["panel_patch"]["quota"]["mem"]["status"], "W");

    let limit_snap = build_mem_snapshot(
        MemorySample {
            total_phys_bytes: 16 * gb,
            avail_phys_bytes: gb,
            total_page_file_bytes: 20 * gb,
            avail_page_file_bytes: gb, // 95%
        },
        now,
    );
    assert_eq!(limit_snap["panel_patch"]["quota"]["mem"]["status"], "L");

    assert!(mem_body_rejects_snapshot(r#"{"accepted":false}"#));
    assert!(!mem_body_rejects_snapshot(r#"{"accepted":true}"#));
    assert!(!mem_body_rejects_snapshot(r#"{"ok":false}"#));
}

#[test]
fn codex_parsers_match_app_server_and_session_contracts() {
    let app_json = r#"{
      "id": "mpt-rate-limits",
      "result": {
        "rateLimits": {
          "limitId": "codex",
          "primary": { "usedPercent": 20, "windowDurationMins": 300, "resetsAt": 1780466783 },
          "secondary": { "usedPercent": 40, "windowDurationMins": 10080, "resetsAt": 1781052383 }
        },
        "rateLimitsByLimitId": {
          "codex_bengalfox": { "limitId": "codex_bengalfox", "primary": { "usedPercent": 0, "windowDurationMins": 300 } },
          "codex": {
            "limitId": "codex",
            "primary": { "usedPercent": 17, "windowDurationMins": 300, "resetsAt": 1780466783 },
            "secondary": { "usedPercent": 72, "windowDurationMins": 10080, "resetsAt": 1781052383 }
          }
        }
      }
    }"#;
    let snap = parse_app_server_response(app_json).unwrap();
    assert_eq!(snap.source, "app-server");
    assert_eq!(snap.short_window.as_ref().unwrap().remaining_percent(), 83);
    assert_eq!(snap.weekly_window.as_ref().unwrap().remaining_percent(), 28);

    let weekly_only = r#"{"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":32,"windowDurationMins":10080,"resetsAt":1781052383},"secondary":null}}}}"#;
    let snap2 = parse_app_server_response(weekly_only).unwrap();
    assert!(snap2.short_window.is_none());
    assert_eq!(
        snap2.weekly_window.as_ref().unwrap().remaining_percent(),
        68
    );

    let snake_session = r#"{"payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":8,"window_minutes":300,"resets_at":1780466783},"secondary":{"used_percent":77,"window_minutes":10080,"resets_at":1781052383}}}}"#;
    let s1 = parse_session_event(snake_session).unwrap();
    assert_eq!(s1.source, "sessions");
    assert_eq!(s1.short_window.as_ref().unwrap().remaining_percent(), 92);
    assert_eq!(s1.weekly_window.as_ref().unwrap().remaining_percent(), 23);

    let camel_session = r#"{"payload":{"type":"tokenCount","rateLimits":{"limitId":"codex","primary":{"usedPercent":14,"windowMinutes":300},"secondary":{"usedPercent":41,"windowDurationMins":10080}}}}"#;
    let s2 = parse_session_event(camel_session).unwrap();
    assert_eq!(s2.short_window.as_ref().unwrap().remaining_percent(), 86);
    assert_eq!(s2.weekly_window.as_ref().unwrap().remaining_percent(), 59);

    assert!(codex_body_rejects_snapshot(r#"{"accepted":false}"#));
    assert!(codex_body_rejects_snapshot(r#"{"ok":false}"#));
    assert!(!codex_body_rejects_snapshot(
        r#"{"ok":true,"accepted":true}"#
    ));
}

#[test]
fn codex_snapshot_truncates_utf8_error_and_preserves_last_good_panel() {
    let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let long_inputs = [
        "a".repeat(127),
        "a".repeat(128),
        "a".repeat(220),
        "中".repeat(60),
        "😀".repeat(40),
        format!("{}😀末", "a".repeat(124)),
    ];
    for err in &long_inputs {
        let built = build_codex_snapshot(
            None,
            Some(err),
            now,
            SessionFreshness::not_applicable(),
            Some("Asia/Shanghai"),
        );
        let actual = built.payload["error"].as_str().unwrap();
        assert!(actual.len() <= 127, "got {} bytes", actual.len());
        assert!(err.starts_with(actual), "must keep intact UTF-8 prefix");
        assert!(!actual.contains('\u{FFFD}'));
        assert_eq!(built.payload["status"], "degraded");
        assert_eq!(built.payload["panel_patch"].as_object().unwrap().len(), 0);
        assert_eq!(built.payload["changed_fields"].as_array().unwrap().len(), 0);
        assert_eq!(built.payload["ttl_s"], 300);
        assert!(built.revision.len() <= 64);
    }

    // Formatters & healthy snapshot.
    assert_eq!(
        format_clock_reset(Some(1_700_000_000), Some("Asia/Shanghai")),
        "06:13"
    );
    assert_eq!(format_duration_reset(Some(1_700_000_030), now), "0m");
    assert_eq!(format_duration_reset(Some(1_700_009_000), now), "2h30");
    assert_eq!(format_duration_reset(Some(1_700_345_600), now), "4d00");

    let snap = CodexQuotaSnapshot {
        short_window: Some(CodexQuotaWindow {
            used_percent: 12.0,
            window_minutes: Some(300),
            resets_at_epoch: Some(unix_secs(now) + 3 * 3600),
        }),
        weekly_window: Some(CodexQuotaWindow {
            used_percent: 30.0,
            window_minutes: Some(10080),
            resets_at_epoch: Some(unix_secs(now) + 2 * 86_400),
        }),
        source: "sessions".to_string(),
    };
    let ok = build_codex_snapshot(
        Some(snap.clone()),
        None,
        now,
        SessionFreshness {
            applicable: true,
            known: true,
            stale: false,
            newest_utc: Some(now),
        },
        Some("Asia/Shanghai"),
    );
    assert_eq!(ok.payload["status"], "ok");
    assert_eq!(ok.payload["changed_fields"].as_array().unwrap().len(), 4);
    assert_eq!(ok.payload["panel_patch"]["quota"]["codex"]["label"], "CDX");
    assert_eq!(
        ok.payload["panel_patch"]["quota"]["codex"]["kind"],
        "double"
    );

    // Stale session freshness still emits values but marks degraded + only status changed.
    let stale_fresh = build_codex_snapshot(
        Some(snap),
        None,
        now,
        SessionFreshness {
            applicable: true,
            known: true,
            stale: true,
            newest_utc: Some(now - Duration::from_secs(600)),
        },
        Some("Asia/Shanghai"),
    );
    assert_eq!(stale_fresh.payload["status"], "degraded");
    assert_eq!(
        stale_fresh.payload["error"],
        "no recent codex rate-limit event"
    );
    assert_eq!(
        stale_fresh.payload["changed_fields"],
        json!(["quota.codex.status"])
    );
    assert!(stale_fresh.payload["panel_patch"]["quota"]["codex"].is_object());

    // Reset time passed -> stale with empty panel_patch.
    let expired = CodexQuotaSnapshot {
        short_window: Some(CodexQuotaWindow {
            used_percent: 50.0,
            window_minutes: Some(300),
            resets_at_epoch: Some(unix_secs(now) - 10),
        }),
        weekly_window: None,
        source: "app-server".to_string(),
    };
    let stale_snap = build_codex_snapshot(
        Some(expired),
        None,
        now,
        SessionFreshness::not_applicable(),
        Some("Asia/Shanghai"),
    );
    assert_eq!(stale_snap.payload["status"], "stale");
    assert_eq!(
        stale_snap.payload["panel_patch"].as_object().unwrap().len(),
        0
    );
}

#[tokio::test]
async fn sessions_reader_and_freshness_use_isolated_temp_dir() {
    let tmp = TempDir::new("sessions");
    let sessions_dir = tmp.path.join("sessions").join("2026");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let jsonl = sessions_dir.join("rollout.jsonl");
    std::fs::write(
        &jsonl,
        "{\"type\":\"other\"}\n{\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex\",\"primary\":{\"used_percent\":25,\"window_minutes\":300,\"resets_at\":1800000000}}}}\n",
    )
    .unwrap();

    let snap = read_from_sessions(&tmp.path, &CancellationToken::new())
        .await
        .expect("read session event");
    assert_eq!(snap.source, "sessions");
    assert_eq!(snap.short_window.unwrap().remaining_percent(), 75);

    let fresh = detect_session_freshness(Some(&tmp.path), SystemTime::now());
    assert!(fresh.applicable && fresh.known && !fresh.stale);
    let unknown = detect_session_freshness(None, SystemTime::now());
    assert!(unknown.applicable && !unknown.known && !unknown.stale);
}

#[tokio::test]
async fn reset_mail_detection_and_outbox_retry_preserve_single_pending_notice() {
    let now = UNIX_EPOCH + Duration::from_secs(1_750_000_000);
    let now_s = unix_secs(now);
    let snap = |used: f64, reset: i64| CodexQuotaSnapshot {
        short_window: Some(CodexQuotaWindow {
            used_percent: used,
            window_minutes: Some(300),
            resets_at_epoch: Some(reset),
        }),
        weekly_window: Some(CodexQuotaWindow {
            used_percent: used,
            window_minutes: Some(10080),
            resets_at_epoch: Some(reset),
        }),
        source: "app-server".to_string(),
    };

    let initial = snap(60.0, now_s + 3600);
    assert!(detect_reset_changes(&initial, &initial, now).is_empty());
    assert!(detect_reset_changes(&initial, &snap(70.0, now_s + 3600), now).is_empty());
    assert_eq!(
        detect_reset_changes(&initial, &snap(0.0, now_s + 3600), now).len(),
        2
    );
    assert_eq!(
        detect_reset_changes(&snap(10.0, now_s - 60), &snap(20.0, now_s + 5 * 3600), now).len(),
        2
    );
    assert!(detect_reset_changes(&initial, &snap(60.0, now_s + 7200), now).is_empty());
    assert!(
        detect_reset_changes(
            &initial,
            &CodexQuotaSnapshot {
                short_window: None,
                weekly_window: None,
                source: "app-server".into(),
            },
            now
        )
        .is_empty()
    );
    assert!(detect_reset_changes(&initial, &snap(f64::NAN, now_s + 3600), now).is_empty());

    let tmp = TempDir::new("reset-mail");
    write_json(
        &tmp.path.join("codex-reset-mail.json"),
        &json!({
            "Enabled": true,
            "Recipient": "test@example.invalid",
            "CliPath": tmp.path.join("missing-mail.exe").display().to_string()
        }),
    );

    let notifier = QuotaResetMail::new(tmp.path.clone());
    let cancel = CancellationToken::new();
    let sends = Arc::new(AtomicUsize::new(0));
    let fail_send = Arc::clone(&sends);
    notifier
        .observe_with_sender(&initial, now, &cancel, |_, _, _| {
            fail_send.fetch_add(1, Ordering::SeqCst);
            async { anyhow::bail!("send failed") }
        })
        .await
        .unwrap();
    assert_eq!(sends.load(Ordering::SeqCst), 0);

    let state_path = tmp.path.join("codex-reset-mail-state.json");
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["Pending"].as_array().unwrap().len(), 0);

    let reset = snap(0.0, now_s + 3600);
    let _ = notifier
        .observe_with_sender(
            &reset,
            now + Duration::from_secs(1),
            &cancel,
            |_, _, _| async { anyhow::bail!("simulated delivery failure") },
        )
        .await;
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["Pending"].as_array().unwrap().len(), 1);

    // Retry on restart does not enqueue duplicate notice.
    let _ = QuotaResetMail::new(tmp.path.clone())
        .observe_with_sender(
            &reset,
            now + Duration::from_secs(2),
            &cancel,
            |_, _, _| async { anyhow::bail!("still failing") },
        )
        .await;
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["Pending"].as_array().unwrap().len(), 1);

    // Successful retry drains outbox.
    QuotaResetMail::new(tmp.path.clone())
        .observe_with_sender(
            &reset,
            now + Duration::from_secs(3),
            &cancel,
            |_, _, _| async { Ok(()) },
        )
        .await
        .unwrap();
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["Pending"].as_array().unwrap().len(), 0);

    // Corrupted state is refused without wiping.
    std::fs::write(&state_path, "{broken").unwrap();
    assert!(
        notifier
            .observe_with_sender(
                &reset,
                now + Duration::from_secs(4),
                &cancel,
                |_, _, _| async { Ok(()) }
            )
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&state_path).unwrap(), "{broken");
}

#[tokio::test]
async fn control_plane_closes_incomplete_headers_and_wakes_long_wait() {
    let tmp = TempDir::new("control");
    let cp = ControlPlane::new(
        MEM_UNIT_ID,
        MEM_SOURCE_ID,
        0,
        &tmp.path,
        MEM_TRIGGER_FILE,
        "xbrd.mem.service.trigger",
    );
    let task = cp.start().await.expect("bind loopback");
    let port = cp.bound_port().unwrap();

    // Incomplete HTTP header is closed after header timeout (~5s).
    let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    client
        .write_all(b"GET /state HTTP/1.1\r\nX-")
        .await
        .unwrap();
    let mut buf = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(8), client.read(&mut buf))
        .await
        .expect("idle socket must close")
        .unwrap();
    assert_eq!(n, 0);

    // Request wakes long wait (request-first and wait-first).
    for request_first in [true, false] {
        let cancel = CancellationToken::new();
        let cp_clone = cp.clone();
        let c_req = cancel.clone();
        let req_handle = if request_first {
            Some(tokio::spawn(async move {
                cp_clone.request_publish(&c_req).await
            }))
        } else {
            None
        };
        if request_first {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let cp_wait = cp.clone();
        let c_wait = cancel.clone();
        let wait_handle = tokio::spawn(async move {
            cp_wait.wait(Duration::from_secs(86_400), &c_wait).await;
        });
        let req_handle = req_handle.unwrap_or_else(|| {
            let cp_clone = cp.clone();
            let c_req = cancel.clone();
            tokio::spawn(async move { cp_clone.request_publish(&c_req).await })
        });
        tokio::time::timeout(Duration::from_secs(2), wait_handle)
            .await
            .expect("wait must wake")
            .unwrap();
        cp.begin_publish();
        cp.end_publish(PublishOutcome::idle());
        let outcome = req_handle.await.unwrap();
        assert_eq!(outcome, PublishOutcome::idle());
    }

    // Maximum interval waits cleanly and cancels immediately in HTTP mode.
    let cancel = CancellationToken::new();
    let cancel_soon = cancel.clone();
    let cp_max = cp.clone();
    let waiting = tokio::spawn(async move {
        cp_max
            .wait(Duration::from_secs(i32::MAX as u64), &cancel_soon)
            .await;
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .expect("max interval wait must cancel")
        .unwrap();

    cp.stop();
    task.abort();
}

#[tokio::test]
async fn trigger_file_client_honors_freshness_corruption_and_http_errors() {
    let tmp = TempDir::new("trigger-client");
    for (source, unit, trigger_name) in [
        (MEM_SOURCE_ID, MEM_UNIT_ID, MEM_TRIGGER_FILE),
        (CODEX_SOURCE_ID, CODEX_UNIT_ID, CODEX_TRIGGER_FILE),
    ] {
        let dir = tmp.path.join(source);
        std::fs::create_dir_all(&dir).unwrap();
        write_degraded_heartbeat(&dir, unit, SystemTime::now(), 300);

        let server = MockHttpServer::start(|_, _, _, _| (200, r#"{"ok":true}"#.into())).await;
        let port: u16 = server.base_url.rsplit(':').next().unwrap().parse().unwrap();
        let client =
            UnitControlClient::new(dir.clone(), Duration::from_secs(1)).with_ports(port, port);

        let first = client.publish_now(source, None).await;
        assert!(first.ok && first.skipped && first.status == "trigger-queued");
        assert!(!first.message.contains("已发布"));
        assert!(
            server.captured().is_empty(),
            "must not contact occupied port"
        );
        let trigger_path = dir.join(trigger_name);
        let first_mtime = std::fs::metadata(&trigger_path)
            .unwrap()
            .modified()
            .unwrap();

        let second = client.publish_now(source, None).await;
        assert!(second.ok);
        let second_mtime = std::fs::metadata(&trigger_path)
            .unwrap()
            .modified()
            .unwrap();
        assert!(second_mtime > first_mtime);
    }

    // Stale heartbeat rejected.
    let stale_dir = tmp.path.join("stale");
    std::fs::create_dir_all(&stale_dir).unwrap();
    write_degraded_heartbeat(
        &stale_dir,
        MEM_UNIT_ID,
        SystemTime::now() - Duration::from_secs(3600),
        300,
    );
    let server = MockHttpServer::start(|_, _, _, _| (200, r#"{"ok":true}"#.into())).await;
    let port: u16 = server.base_url.rsplit(':').next().unwrap().parse().unwrap();
    let client =
        UnitControlClient::new(stale_dir.clone(), Duration::from_secs(1)).with_ports(port, port);
    let res = client.publish_now(MEM_SOURCE_ID, None).await;
    assert!(!res.ok);
    assert!(!stale_dir.join(MEM_TRIGGER_FILE).exists());
    assert!(server.captured().is_empty());

    // Huge corrupt interval cannot authorize a 2-day-old heartbeat.
    write_degraded_heartbeat(
        &stale_dir,
        MEM_UNIT_ID,
        SystemTime::now() - Duration::from_secs(2 * 86_400),
        i64::MAX,
    );
    let res = client.publish_now(MEM_SOURCE_ID, None).await;
    assert!(!res.ok);
    assert!(!stale_dir.join(MEM_TRIGGER_FILE).exists());

    // Write failure (trigger path is a directory) never reports queued.
    let fail_dir = tmp.path.join("write-fail");
    std::fs::create_dir_all(fail_dir.join(MEM_TRIGGER_FILE)).unwrap();
    write_degraded_heartbeat(&fail_dir, MEM_UNIT_ID, SystemTime::now(), 300);
    let client = UnitControlClient::new(fail_dir, Duration::from_secs(1)).with_ports(port, port);
    let res = client.publish_now(MEM_SOURCE_ID, None).await;
    assert!(!res.ok && res.status != "trigger-queued");

    // Cancellation does not write trigger or hit HTTP.
    let cancel_dir = tmp.path.join("cancel");
    std::fs::create_dir_all(&cancel_dir).unwrap();
    write_degraded_heartbeat(&cancel_dir, MEM_UNIT_ID, SystemTime::now(), 300);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let client =
        UnitControlClient::new(cancel_dir.clone(), Duration::from_secs(1)).with_ports(port, port);
    let res = client.publish_now(MEM_SOURCE_ID, Some(&cancelled)).await;
    assert!(!res.ok);
    assert!(!cancel_dir.join(MEM_TRIGGER_FILE).exists());
    assert!(server.captured().is_empty());

    // HTTP 500 with {"ok":true} remains a failure!
    let err_server = MockHttpServer::start(|_, _, _, _| (500, r#"{"ok":true}"#.into())).await;
    let err_port: u16 = err_server
        .base_url
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let client = UnitControlClient::new(tmp.path.join("no-hb"), Duration::from_secs(1))
        .with_ports(err_port, err_port);
    let res = client.publish_now(MEM_SOURCE_ID, None).await;
    assert!(!res.ok);

    // Disabled response is truthful.
    let dis_server = MockHttpServer::start(|_, _, _, _| {
        (
            200,
            r#"{"ok":true,"skipped":true,"status":"disabled"}"#.into(),
        )
    })
    .await;
    let dis_port: u16 = dis_server
        .base_url
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let client = UnitControlClient::new(tmp.path.join("no-hb"), Duration::from_secs(1))
        .with_ports(dis_port, dis_port);
    let res = client.publish_now(MEM_SOURCE_ID, None).await;
    assert!(res.ok && res.skipped && res.status == "disabled");
    assert!(!res.message.contains("已排队") && !res.message.contains("已发布"));

    // Unknown source rejected.
    let res = client.publish_now("quota.other", None).await;
    assert!(!res.ok);
}

#[tokio::test]
async fn mem_resident_loop_degrades_reloads_and_triggers_without_restart() {
    let tmp = TempDir::new("mem-resident");
    let data_root = tmp.path.join("data");
    let tool_data_root = data_root.join("state").join("tools").join("xbrd");
    let platform_hb = data_root
        .join("state")
        .join(format!("{MEM_UNIT_ID}.heartbeat"));
    let settings_path = tmp.path.join("settings.json");
    write_json(
        &settings_path,
        &json!({ "enableMemSource": false, "memIntervalSeconds": 300, "publisherUrl": "http://127.0.0.1:9" }),
    );

    let mock_pub =
        MockHttpServer::start(|_, _, _, code| (code, r#"{"accepted":true}"#.into())).await;
    let blocker = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let blocked_port = blocker.local_addr().unwrap().port();
    let collections = Arc::new(AtomicUsize::new(0));
    let coll_count = Arc::clone(&collections);

    let reader = ServiceSettingsReader::new(
        "mem",
        Some(settings_path.clone()),
        ServiceSettings {
            publisher: "http://env.invalid".into(),
            enabled: true,
            interval_seconds: 300,
        },
    );
    let config = MemRunConfig {
        tool_data_root: tool_data_root.clone(),
        platform_heartbeat_file: platform_hb.clone(),
        control_port: blocked_port,
        once: false,
        dry_run: false,
        router_token: None,
        collector: Some(Arc::new(move || {
            coll_count.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "revision": "fake-mem", "source_id": "quota.mem" }))
        })),
    };

    let cancel = CancellationToken::new();
    let running = tokio::spawn(run_mem_service(reader, config, cancel.clone()));
    let hb_path = tool_data_root.join(format!("{MEM_UNIT_ID}.heartbeat"));

    wait_until(|| hb_path.is_file() && platform_hb.is_file()).await;
    let hb: Value = serde_json::from_str(&std::fs::read_to_string(&hb_path).unwrap()).unwrap();
    assert_eq!(hb["status"], "disabled");
    assert_eq!(hb["control"], "trigger-file");
    assert_eq!(collections.load(Ordering::SeqCst), 0);

    // Enable and point to mock publisher -> trigger fires publish.
    write_json(
        &settings_path,
        &json!({
            "enableMemSource": true,
            "memIntervalSeconds": 11,
            "publisherUrl": mock_pub.base_url
        }),
    );
    let client = UnitControlClient::new(tool_data_root.clone(), Duration::from_secs(2))
        .with_ports(blocked_port, blocked_port);
    let q = client.publish_now(MEM_SOURCE_ID, None).await;
    assert!(q.ok && q.status == "trigger-queued");
    wait_until(|| collections.load(Ordering::SeqCst) == 1).await;
    wait_until(|| {
        std::fs::read_to_string(&hb_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .is_some_and(|v| v["httpStatus"] == 200)
    })
    .await;

    // 504 failure recorded cleanly.
    mock_pub.status_code.store(504, Ordering::SeqCst);
    let _ = client.publish_now(MEM_SOURCE_ID, None).await;
    wait_until(|| {
        std::fs::read_to_string(&hb_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .is_some_and(|v| v["httpStatus"] == 504)
    })
    .await;

    // Disable stops collection.
    mock_pub.status_code.store(200, Ordering::SeqCst);
    write_json(
        &settings_path,
        &json!({
            "enableMemSource": false,
            "memIntervalSeconds": 13,
            "publisherUrl": "http://disabled.invalid"
        }),
    );
    let _ = client.publish_now(MEM_SOURCE_ID, None).await;
    wait_until(|| {
        std::fs::read_to_string(&hb_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .is_some_and(|v| v["status"] == "disabled" && v["intervalSeconds"] == 13)
    })
    .await;
    let count_before_bad = collections.load(Ordering::SeqCst);
    std::fs::write(&settings_path, r#"{"broken"#).unwrap();
    let _ = client.publish_now(MEM_SOURCE_ID, None).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(collections.load(Ordering::SeqCst), count_before_bad);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), running)
        .await
        .expect("service must stop cleanly")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn codex_once_writes_heartbeats_and_posts_bounded_snapshot() {
    let tmp = TempDir::new("codex-once");
    let tool_data_root = tmp.path.join("state").join("tools").join("xbrd");
    let platform_hb = tmp
        .path
        .join("state")
        .join(format!("{CODEX_UNIT_ID}.heartbeat"));
    let settings_path = tmp.path.join("settings.json");
    let mock_pub =
        MockHttpServer::start(|_, _, _, _| (200, r#"{"accepted":true,"ok":true}"#.into())).await;
    write_json(
        &settings_path,
        &json!({ "enableCodexSource": true, "codexIntervalSeconds": 300, "publisherUrl": mock_pub.base_url }),
    );

    let reader = ServiceSettingsReader::new(
        "codex",
        Some(settings_path),
        ServiceSettings {
            publisher: "http://env.invalid".into(),
            enabled: true,
            interval_seconds: 300,
        },
    );
    let config = CodexRunConfig {
        tool_data_root: tool_data_root.clone(),
        platform_heartbeat_file: platform_hb.clone(),
        control_port: 0,
        once: true,
        dry_run: false,
        router_token: None,
        codex_home: Some(tmp.path.join("empty-codex")),
        display_tz: Some("Asia/Shanghai".into()),
        reader: Some(Arc::new(|_| {
            Box::pin(async {
                let now_s = unix_secs(SystemTime::now());
                Ok(CodexQuotaSnapshot {
                    short_window: Some(CodexQuotaWindow {
                        used_percent: 12.0,
                        window_minutes: Some(300),
                        resets_at_epoch: Some(now_s + 3 * 3600),
                    }),
                    weekly_window: Some(CodexQuotaWindow {
                        used_percent: 30.0,
                        window_minutes: Some(10080),
                        resets_at_epoch: Some(now_s + 2 * 86_400),
                    }),
                    source: "app-server".into(),
                })
            })
        })),
    };

    run_codex_service(reader, config, CancellationToken::new())
        .await
        .expect("codex --once");
    assert!(platform_hb.is_file());
    let hb: Value = serde_json::from_str(
        &std::fs::read_to_string(tool_data_root.join(format!("{CODEX_UNIT_ID}.heartbeat")))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(hb["status"], "ok");
    let captured = mock_pub.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].1, "/api/v1/sources/quota.codex/snapshot");
    let payload: Value = serde_json::from_str(&captured[0].2).unwrap();
    assert_eq!(payload["schema"], "xbrd.source.snapshot.v1");
    assert_eq!(payload["panel_patch"]["quota"]["codex"]["label"], "CDX");
}

#[tokio::test]
async fn publisher_control_plane_execute_and_panel_parser() {
    let server = MockHttpServer::start(|method, path, _, code| {
        if path == "/health" {
            return (200, r#"{"ok":true,"panel_ok":true,"source_count":8}"#.into());
        }
        if path == "/api/v1/sources" {
            return (
                200,
                r#"{"ok":true,"schema":"xbrd.source.summary.v1","schema_version":1,"sources":[{"source_id":"quota.lab","effective_status":"ok","capabilities":["refresh","disable","log"]}]}"#.into(),
            );
        }
        if path == "/panel.json" {
            return (
                200,
                r#"{"schema":"xbrd.panel.v1","schema_version":1,"updated":"2026-09-22","status":{"wifi":"ok"},"weather":{"temp":"24C"},"plan":{"todos":[{"text":"Ship Rust","meta":"P0"}]},"quota":{"codex":{"h5_left":"80%"}}}"#.into(),
            );
        }
        if path.starts_with("/api/v1/sources/quota.mem/refresh") && method == "POST" {
            return (code, r#"{"ok":true,"lines":[]}"#.into());
        }
        if path.starts_with("/api/v1/sources/quota.mem/log") {
            return (code, r#"{"ok":true,"lines":["line1"]}"#.into());
        }
        if path.starts_with("/api/v1/sources/old.source/") {
            return (404, r#"{"ok":false}"#.into());
        }
        (200, r#"{"ok":true,"exit_code":0,"duration_ms":12,"snapshot_updated":true}"#.into())
    })
    .await;

    let tmp = TempDir::new("execute");
    let settings_file = tmp.path.join("modules").join("xbrd").join("settings.json");
    write_json(&settings_file, &json!({ "publisherUrl": server.base_url }));

    let health = execute_with(
        &tmp.path,
        "xbrd.health",
        json!({}),
        ExecuteOverrides::default(),
    )
    .await
    .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["source_count"], 8);

    let snap = execute_with(
        &tmp.path,
        "xbrd.snapshot",
        json!({}),
        ExecuteOverrides::default(),
    )
    .await
    .unwrap();
    assert_eq!(snap["ok"], true);
    assert_eq!(snap["panel"]["todosText"], "todos 1 项：Ship Rust(P0)");

    let nav = execute_with(
        &tmp.path,
        "xbrd.open.panel",
        json!({}),
        ExecuteOverrides::default(),
    )
    .await
    .unwrap();
    assert_eq!(nav["url"], format!("{}/panel-app/", server.base_url));

    // HTTP 500 overrides {"ok":true} JSON for both control and log endpoints.
    server.status_code.store(500, Ordering::SeqCst);
    let client = PublisherClient::new(Duration::from_secs(2), None).unwrap();
    let ctrl = client
        .refresh_source(&server.base_url, "quota.mem")
        .await
        .unwrap();
    assert_eq!(ctrl["ok"], false);
    let log = client
        .get_source_log(&server.base_url, "quota.mem", 10)
        .await
        .unwrap();
    assert_eq!(log["ok"], false);
    assert_eq!(log["httpStatus"], 500);

    // HTTP 404 yields unsupported.
    let unsup = client
        .refresh_source(&server.base_url, "old.source")
        .await
        .unwrap();
    assert_eq!(unsup["status"], "unsupported");

    // Path traversal sourceId rejected before HTTP.
    for bad in ["../evil", "a/b", "a?b", "a b", ""] {
        assert!(validate_source_id(bad).is_err(), "expected reject: {bad}");
    }

    // Panel parser omits quota and flattens other sections.
    let panel = parse_panel(
        r#"{"schema":"xbrd.panel.v1","schema_version":1,"status":{"wifi":"ok"},"quota":{"mem":{"left":"10"}}}"#,
        "http://panel.invalid/panel.json",
    );
    assert_eq!(panel["ok"], true);
    assert!(panel.get("quota").is_none());
    assert_eq!(panel["statusFields"].as_array().unwrap().len(), 1);

    // Unknown unit rejected.
    assert!(
        run(
            tmp.path.clone(),
            "xbrd.unknown.service".into(),
            CancellationToken::new()
        )
        .await
        .is_err()
    );
}

async fn wait_until(mut predicate: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for condition");
}

#[tokio::test]
async fn open_panel_validates_http_urls_supports_raw_and_rejects_bad_schemes_or_userinfo() {
    let tmp = TempDir::new("open-panel");
    let settings_file = tmp.path.join("settings.json");
    let overrides = ExecuteOverrides {
        settings_file: Some(settings_file.clone()),
        ..Default::default()
    };

    write_json(
        &settings_file,
        &json!({
            "publisherUrl": "https://panel.example.test:8443/",
            "panelUrl": "https://panel.example.test:8443/panel.json"
        }),
    );

    for cmd in ["xbrd.open.panel", "open.panel"] {
        let nav = execute_with(&tmp.path, cmd, json!({}), overrides.clone())
            .await
            .expect("open.panel should succeed");
        assert_eq!(nav["ok"], true);
        assert_eq!(nav["kind"], "navigation");
        assert_eq!(nav["routeId"], "panel");
        assert_eq!(nav["url"], "https://panel.example.test:8443/panel-app/");
        assert_eq!(nav["panelUrl"], "https://panel.example.test:8443/panel.json");
        assert_eq!(nav["openExternal"], false);
        assert_eq!(nav["launchHandledByHost"], true);
    }

    let raw_nav = execute_with(&tmp.path, "open.panel", json!({ "raw": true }), overrides.clone())
        .await
        .expect("raw panel URL should succeed");
    assert_eq!(raw_nav["url"], "https://panel.example.test:8443/panel.json");

    // Directory-style raw panelUrl preserves trailing slash, and trailing slash on publisherUrl
    // does not produce a double slash in the derived panel.json URL.
    write_json(
        &settings_file,
        &json!({
            "publisherUrl": "https://panel.example.test:8443/",
            "panelUrl": "https://panel.example.test:8443/custom-panel/"
        }),
    );
    let raw_dir_nav =
        execute_with(&tmp.path, "open.panel", json!({ "raw": true }), overrides.clone())
            .await
            .expect("raw directory panel URL should succeed");
    assert_eq!(raw_dir_nav["url"], "https://panel.example.test:8443/custom-panel/");
    assert_eq!(raw_dir_nav["panelUrl"], "https://panel.example.test:8443/custom-panel/");

    write_json(
        &settings_file,
        &json!({
            "publisherUrl": "https://panel.example.test:8443/"
        }),
    );
    let derived_nav = execute_with(&tmp.path, "open.panel", json!({}), overrides.clone())
        .await
        .expect("open.panel with derived panelUrl should succeed");
    assert_eq!(derived_nav["url"], "https://panel.example.test:8443/panel-app/");
    assert_eq!(derived_nav["panelUrl"], "https://panel.example.test:8443/panel.json");

    // Non-http(s) scheme rejected.
    write_json(&settings_file, &json!({ "publisherUrl": "file:///etc/passwd" }));
    let err = execute_with(&tmp.path, "open.panel", json!({}), overrides.clone())
        .await
        .expect_err("file:// must be rejected");
    assert!(err.to_string().contains("unsupported scheme"));

    // Userinfo URL rejected without leaking password.
    write_json(
        &settings_file,
        &json!({ "publisherUrl": "https://alice:top-secret-pw@panel.example.test" }),
    );
    let err = execute_with(&tmp.path, "open.panel", json!({}), overrides.clone())
        .await
        .expect_err("userinfo URL must be rejected");
    assert!(!err.to_string().contains("top-secret-pw"));

    // Invalid panelUrl omitted from app navigation and rejected for raw mode.
    write_json(
        &settings_file,
        &json!({
            "publisherUrl": "https://panel.example.test",
            "panelUrl": "javascript:alert(1)"
        }),
    );
    let ok_app = execute_with(&tmp.path, "open.panel", json!({}), overrides.clone())
        .await
        .unwrap();
    assert!(ok_app["panelUrl"].is_null());
    assert!(
        execute_with(&tmp.path, "open.panel", json!({ "raw": true }), overrides)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn quota_read_is_strictly_read_only_supports_fixtures_and_cancel() {
    use mpt_xbrd::{ExecuteContext, execute_with_context};

    let tmp = TempDir::new("quota-ro");
    let tool_data_root = tmp.path.join("state").join("tools").join("xbrd");
    let settings_file = tmp.path.join("settings.json");
    let server = MockHttpServer::start(|_, _, _, _| (500, "unexpected".into())).await;
    write_json(&settings_file, &json!({ "publisherUrl": server.base_url }));

    let codex_home = tmp.path.join("codex-home");
    let sessions_dir = codex_home.join("sessions").join("2026");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let now_s = unix_secs(SystemTime::now());
    let session_line = json!({
        "payload": {
            "type": "token_count",
            "rate_limits": {
                "limit_id": "codex",
                "primary": { "used_percent": 20, "window_minutes": 300, "resets_at": now_s + 7200 },
                "secondary": { "used_percent": 40, "window_minutes": 10080, "resets_at": now_s + 172_800 }
            }
        }
    });
    std::fs::write(
        sessions_dir.join("rollout.jsonl"),
        format!("{session_line}\n"),
    )
    .unwrap();

    let ctx = ExecuteContext {
        overrides: ExecuteOverrides {
            settings_file: Some(settings_file.clone()),
            tool_data_root: Some(tool_data_root.clone()),
            ..Default::default()
        },
        mem_collector: Some(Arc::new(|| {
            Ok(build_mem_snapshot(
                MemorySample {
                    total_phys_bytes: 16 * 1024 * 1024 * 1024,
                    avail_phys_bytes: 10 * 1024 * 1024 * 1024,
                    total_page_file_bytes: 20 * 1024 * 1024 * 1024,
                    avail_page_file_bytes: 10 * 1024 * 1024 * 1024,
                },
                SystemTime::now(),
            ))
        })),
        codex_home: Some(codex_home.clone()),
        display_tz: Some("Asia/Shanghai".into()),
        ..Default::default()
    };
    let result = execute_with_context(&tmp.path, "xbrd.quota.read", json!({}), ctx)
        .await
        .expect("quota.read should succeed");
    assert_eq!(result["ok"], true);
    assert_eq!(result["readOnly"], true);
    assert_eq!(result["cancelled"], false);
    assert_eq!(result["mem"]["left"], "6.0");
    assert_eq!(result["mem"]["quotaStatus"], "OK");
    assert_eq!(result["codex"]["h5_left"], "80%");
    assert_eq!(result["codex"]["d7_left"], "60%");
    assert_eq!(result["codex"]["freshness"], "fresh");
    assert!(server.captured().is_empty(), "quota.read must never POST");
    assert!(!tool_data_root.exists(), "quota.read must not create heartbeat files");
    assert!(!tmp.path.join("codex-reset-mail-state.json").exists());

    // Pre-cancelled read returns cancelled cleanly.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let cancel_ctx = ExecuteContext {
        overrides: ExecuteOverrides {
            settings_file: Some(settings_file.clone()),
            tool_data_root: Some(tool_data_root.clone()),
            ..Default::default()
        },
        cancel: Some(cancelled),
        codex_home: Some(codex_home),
        ..Default::default()
    };
    let res = execute_with_context(
        &tmp.path,
        "quota.read",
        json!({ "scope": "codex" }),
        cancel_ctx,
    )
    .await
    .unwrap();
    assert_eq!(res["ok"], false);
    assert_eq!(res["cancelled"], true);
    assert!(res["mem"].is_null());
    assert_eq!(res["codex"]["status"], "cancelled");

    // Injected reader error is redacted and capped at 127 UTF-8 bytes.
    let err_ctx = ExecuteContext {
        overrides: ExecuteOverrides {
            settings_file: Some(settings_file.clone()),
            tool_data_root: Some(tool_data_root),
            ..Default::default()
        },
        codex_reader: Some(Arc::new(|_| {
            Box::pin(async {
                anyhow::bail!("Bearer super-secret-jwt-value {}", "中".repeat(60))
            })
        })),
        ..Default::default()
    };
    let err_res = execute_with_context(
        &tmp.path,
        "quota.read",
        json!({ "scope": "codex" }),
        err_ctx,
    )
    .await
    .unwrap();
    let err_text = err_res["codex"]["error"].as_str().unwrap();
    assert!(!err_text.contains("super-secret-jwt-value"));
    assert!(err_text.len() <= 127);

    // Invalid scope rejected.
    assert!(
        execute_with(
            &tmp.path,
            "quota.read",
            json!({ "scope": "bogus" }),
            ExecuteOverrides {
                settings_file: Some(settings_file),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn settings_get_and_set_validate_preserve_keys_and_reject_secrets() {
    let tmp = TempDir::new("settings-cmd");
    let settings_file = tmp.path.join("settings.json");
    write_json(
        &settings_file,
        &json!({
            "publisherUrl": "http://existing.invalid:8080",
            "memIntervalSeconds": 120,
            "routerToken": "legacy-secret-must-not-leak"
        }),
    );
    let overrides = ExecuteOverrides {
        settings_file: Some(settings_file.clone()),
        ..Default::default()
    };

    let diag = execute_with(&tmp.path, "xbrd.settings.get", json!({}), overrides.clone())
        .await
        .unwrap();
    assert_eq!(diag["settingsValid"], true);
    assert!(!diag.to_string().contains("legacy-secret-must-not-leak"));

    // Configuring routerToken writes to the dedicated local secret file, never settings.json,
    // and never leaks the token in diagnostics.
    let with_token = execute_with(
        &tmp.path,
        "xbrd.settings.set",
        json!({ "routerToken": "configured-secret-token" }),
        overrides.clone(),
    )
    .await
    .unwrap();
    assert_eq!(with_token["routerTokenConfigured"], true);
    assert!(!with_token.to_string().contains("configured-secret-token"));
    let settings_raw = std::fs::read_to_string(&settings_file).unwrap();
    assert!(!settings_raw.contains("configured-secret-token"));
    assert_eq!(
        mpt_xbrd::settings::read_router_token(Some(&settings_file), Some(&tmp.path)).as_deref(),
        Some("configured-secret-token")
    );

    // Clearing routerToken removes the local secret file cleanly.
    let cleared = execute_with(
        &tmp.path,
        "xbrd.settings.set",
        json!({ "routerToken": "" }),
        overrides.clone(),
    )
    .await
    .unwrap();
    assert_eq!(cleared["routerTokenConfigured"], false);

    // Unknown secret keys and unknown keys must be rejected.
    for bad_patch in [
        json!({ "apiToken": "nope" }),
        json!({ "password": "nope" }),
        json!({ "unknownKey": 1 }),
        json!({ "publisherUrl": "ftp://bad.invalid" }),
        json!({ "publisherUrl": "http://user:pw-hidden@bad.invalid" }),
    ] {
        let err = execute_with(
            &tmp.path,
            "xbrd.settings.set",
            bad_patch,
            overrides.clone(),
        )
        .await
        .expect_err("invalid patch must fail");
        assert!(!err.to_string().contains("pw-hidden"));
    }

    // xbrd.quota.cancel is wired and succeeds cleanly.
    let cancelled = execute_with(&tmp.path, "xbrd.quota.cancel", json!({}), overrides.clone())
        .await
        .unwrap();
    assert_eq!(cancelled["ok"], true);
    assert_eq!(cancelled["cancelled"], true);

    // Valid partial update preserves publisherUrl and clamps intervals/timeout.
    let updated = execute_with(
        &tmp.path,
        "xbrd.settings.set",
        json!({
            "enableMemSource": false,
            "memIntervalSeconds": 1,
            "connectionTimeoutMs": 5
        }),
        overrides,
    )
    .await
    .unwrap();
    assert_eq!(updated["publisherUrl"], "http://existing.invalid:8080");
    assert_eq!(updated["enableMemSource"], false);
    assert_eq!(updated["memIntervalSeconds"], 5);
    assert_eq!(updated["connectionTimeoutMs"], 100);
}

#[tokio::test]
async fn local_status_reports_stale_pending_trigger_backoff_and_ui_quota_logs() {
    use mpt_xbrd::{ExecuteContext, execute_with_context};

    let tmp = TempDir::new("local-status");
    let tool_data_root = tmp.path.join("state").join("tools").join("xbrd");
    let ui_quota_root = tmp.path.join("ui-quota");
    let logs_dir = ui_quota_root.join("logs");
    std::fs::create_dir_all(&tool_data_root).unwrap();
    std::fs::create_dir_all(&logs_dir).unwrap();
    std::fs::write(logs_dir.join("worker.log"), "ok").unwrap();

    let old = SystemTime::now() - Duration::from_secs(900);
    write_json(
        &tool_data_root.join(format!("{MEM_UNIT_ID}.heartbeat")),
        &json!({
            "unit": MEM_UNIT_ID,
            "status": "error",
            "control": "trigger-file",
            "observedAt": format_iso_utc(old),
            "intervalSeconds": 60,
            "consecutiveFailures": 3,
            "backoffSeconds": 240,
            "error": "HTTP 401 Bearer secret-hb-token",
            "publisher": "http://u:p@pub.invalid"
        }),
    );
    std::fs::write(tool_data_root.join(MEM_TRIGGER_FILE), "pending").unwrap();
    std::fs::write(
        tool_data_root.join(format!("{CODEX_UNIT_ID}.heartbeat")),
        "{broken",
    )
    .unwrap();

    let ctx = ExecuteContext {
        overrides: ExecuteOverrides {
            tool_data_root: Some(tool_data_root),
            ..Default::default()
        },
        ui_quota_state_root: Some(ui_quota_root),
        ..Default::default()
    };
    let res = execute_with_context(&tmp.path, "xbrd.local.status", json!({}), ctx)
        .await
        .unwrap();
    assert_eq!(res["ok"], true);
    let mem = &res["units"][MEM_UNIT_ID];
    assert_eq!(mem["stale"], true);
    assert_eq!(mem["triggerPending"], true);
    assert_eq!(mem["backoffSeconds"], 240);
    assert!(!mem["error"].as_str().unwrap().contains("secret-hb-token"));
    assert!(!mem["publisher"].as_str().unwrap().contains("u:p@"));
    assert_eq!(res["units"][CODEX_UNIT_ID]["status"], "corrupt-heartbeat");
    assert_eq!(res["uiQuotaWorker"]["status"], "ok");
    assert_eq!(res["uiQuotaWorker"]["logFiles"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn mem_and_codex_backoff_scales_resets_and_exposes_control_state() {
    use mpt_xbrd::codex_quota::run_codex_service_with_backoff;
    use mpt_xbrd::mem::run_mem_service_with_backoff;
    use mpt_xbrd::time_util::compute_backoff_duration;

    assert_eq!(
        compute_backoff_duration(Duration::from_secs(30), 0, Duration::from_secs(300)),
        Duration::from_secs(30)
    );
    assert_eq!(
        compute_backoff_duration(Duration::from_secs(30), 1, Duration::from_secs(300)),
        Duration::from_secs(30)
    );
    assert_eq!(
        compute_backoff_duration(Duration::from_secs(30), 2, Duration::from_secs(300)),
        Duration::from_secs(60)
    );
    assert_eq!(
        compute_backoff_duration(Duration::from_secs(30), 5, Duration::from_secs(300)),
        Duration::from_secs(300)
    );
    assert_eq!(
        compute_backoff_duration(Duration::from_secs(600), 4, Duration::from_secs(300)),
        Duration::from_secs(600)
    );

    // ControlPlane /state surfaces retry state.
    let tmp = TempDir::new("backoff");
    let cp = ControlPlane::new(MEM_UNIT_ID, MEM_SOURCE_ID, 0, &tmp.path, MEM_TRIGGER_FILE, "alias");
    let task = cp.start().await.expect("bind");
    let port = cp.bound_port().unwrap();
    cp.set_retry_state(4, Some(SystemTime::now() + Duration::from_secs(120)));
    let client = UnitControlClient::new(tmp.path.clone(), Duration::from_secs(1)).with_ports(port, port);
    let state = client.get_state(MEM_SOURCE_ID).await.unwrap();
    assert_eq!(state["consecutive_failures"], 4);
    assert!(!state["next_retry_at"].as_str().unwrap().is_empty());
    cp.stop();
    task.abort();

    // Mem unit backs off 40ms -> 80ms -> recovers to 0 and redacts token in error body.
    let mem_calls = Arc::new(AtomicUsize::new(0));
    let mem_calls_srv = Arc::clone(&mem_calls);
    let mem_pub = MockHttpServer::start(move |_, _, _, _| {
        let n = mem_calls_srv.fetch_add(1, Ordering::SeqCst);
        if n < 2 {
            (500, r#"{"error":"bad Bearer mem-secret-token"}"#.into())
        } else {
            (200, r#"{"accepted":true}"#.into())
        }
    })
    .await;
    let mem_root = tmp.path.join("mem-data");
    let mem_settings = tmp.path.join("mem-settings.json");
    write_json(
        &mem_settings,
        &json!({ "enableMemSource": true, "memIntervalSeconds": 300, "publisherUrl": mem_pub.base_url }),
    );
    let mem_reader = ServiceSettingsReader::new(
        "mem",
        Some(mem_settings),
        ServiceSettings {
            publisher: mem_pub.base_url.clone(),
            enabled: true,
            interval_seconds: 300,
        },
    );
    let mem_cfg = MemRunConfig {
        tool_data_root: mem_root.clone(),
        platform_heartbeat_file: tmp.path.join("mem.hb"),
        control_port: 0,
        once: false,
        dry_run: false,
        router_token: Some("mem-secret-token".into()),
        collector: Some(Arc::new(|| Ok(json!({ "revision": "r1" })))),
    };
    let mem_cancel = CancellationToken::new();
    let mem_handle = tokio::spawn(run_mem_service_with_backoff(
        mem_reader,
        mem_cfg,
        mem_cancel.clone(),
        Some(Duration::from_millis(40)),
        Duration::from_millis(160),
    ));
    let mem_hb = mem_root.join(format!("{MEM_UNIT_ID}.heartbeat"));
    wait_until(|| {
        std::fs::read_to_string(&mem_hb)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .is_some_and(|v| v["status"] == "ok" && v["consecutiveFailures"] == 0 && v["backoffMs"] == 0)
    })
    .await;
    mem_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), mem_handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Codex unit records redacted failure + backoffMs and cancels promptly.
    let codex_pub =
        MockHttpServer::start(|_, _, _, _| (500, r#"{"error":"Bearer codex-secret-tok"}"#.into()))
            .await;
    let codex_root = tmp.path.join("codex-data");
    let codex_settings = tmp.path.join("codex-settings.json");
    write_json(
        &codex_settings,
        &json!({ "enableCodexSource": true, "codexIntervalSeconds": 300, "publisherUrl": codex_pub.base_url }),
    );
    let codex_reader = ServiceSettingsReader::new(
        "codex",
        Some(codex_settings),
        ServiceSettings {
            publisher: codex_pub.base_url.clone(),
            enabled: true,
            interval_seconds: 300,
        },
    );
    let codex_cfg = CodexRunConfig {
        tool_data_root: codex_root.clone(),
        platform_heartbeat_file: tmp.path.join("codex.hb"),
        control_port: 0,
        once: false,
        dry_run: false,
        router_token: Some("codex-secret-tok".into()),
        codex_home: Some(tmp.path.join("empty")),
        display_tz: Some("Asia/Shanghai".into()),
        reader: Some(Arc::new(|_| {
            Box::pin(async {
                let now_s = unix_secs(SystemTime::now());
                Ok(CodexQuotaSnapshot {
                    short_window: Some(CodexQuotaWindow {
                        used_percent: 10.0,
                        window_minutes: Some(300),
                        resets_at_epoch: Some(now_s + 3600),
                    }),
                    weekly_window: None,
                    source: "app-server".into(),
                })
            })
        })),
    };
    let codex_cancel = CancellationToken::new();
    let codex_handle = tokio::spawn(run_codex_service_with_backoff(
        codex_reader,
        codex_cfg,
        codex_cancel.clone(),
        Some(Duration::from_millis(40)),
        Duration::from_millis(160),
    ));
    let codex_hb = codex_root.join(format!("{CODEX_UNIT_ID}.heartbeat"));
    wait_until(|| {
        std::fs::read_to_string(&codex_hb)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .is_some_and(|v| v["status"] == "publish-error" && v["backoffMs"] == 40)
    })
    .await;
    let hb_text = std::fs::read_to_string(&codex_hb).unwrap();
    assert!(!hb_text.contains("codex-secret-tok"));
    codex_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), codex_handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn publisher_redacts_secrets_in_errors_cancels_stalled_and_classifies_panel() {
    use mpt_xbrd::publisher::{classify_panel_status, parse_sources};

    let server = MockHttpServer::start(|_, path, _, _| {
        if path.contains("refresh") {
            return (
                500,
                r#"{"ok":false,"error":"denied Bearer leaked-jwt","stdout_tail":"token=leaked-out"}"#
                    .into(),
            );
        }
        if path.contains("/log") {
            return (
                200,
                r#"{"ok":true,"lines":["ok line","url https://u:pw-log@host.invalid/p"]}"#.into(),
            );
        }
        (200, "{}".into())
    })
    .await;
    let client = PublisherClient::new(Duration::from_secs(2), Some("my-router-tok".into())).unwrap();
    let ctrl = client
        .refresh_source_with_cancel(&server.base_url, "quota.lab", None)
        .await
        .unwrap();
    let ctrl_str = ctrl.to_string();
    assert!(!ctrl_str.contains("leaked-jwt"));
    assert!(!ctrl_str.contains("leaked-out"));

    let log = client
        .get_source_log_with_cancel(&server.base_url, "quota.lab", 50, None)
        .await
        .unwrap();
    assert!(!log.to_string().contains("pw-log"));

    // Cancellation against stalled listener.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stall_task = tokio::spawn(async move {
        if let Ok((mut s, _)) = listener.accept().await {
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });
    let cancel = CancellationToken::new();
    let cancel_soon = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_soon.cancel();
    });
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        client.get_health_with_cancel(&format!("http://{addr}"), Some(&cancel)),
    )
    .await
    .expect("must cancel promptly");
    assert_eq!(res["ok"], false);
    assert!(res["error"].as_str().unwrap().contains("取消"));
    stall_task.abort();

    // Panel severity classification & source summary counters.
    assert_eq!(classify_panel_status("ok"), "ready");
    assert_eq!(classify_panel_status("15%"), "degraded");
    assert_eq!(classify_panel_status("5%"), "error");
    assert_eq!(classify_panel_status("auth failed"), "error");
    let panel = parse_panel(
        r#"{"schema":"xbrd.panel.v1","schema_version":1,"status":{"wifi":"ok","battery":"15%"}}"#,
        "http://panel.invalid/panel.json",
    );
    assert_eq!(panel["statusSeverity"], "degraded");
    let sources = parse_sources(
        r#"{"ok":true,"sources":[{"source_id":"a","enabled":false,"capabilities":["refresh","disable"]},{"source_id":"b","enabled":true,"capabilities":[]}]}"#,
        "http://panel.invalid/api/v1/sources",
    );
    assert_eq!(sources["controlPlaneAvailable"], true);
    assert_eq!(sources["disabledCount"], 1);
    assert_eq!(sources["refreshableCount"], 1);
}

#[test]
fn write_atomic_concurrent_overwrites_stay_intact() {
    let tmp = TempDir::new("atomic");
    let target = tmp.path.join("state.json");
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let p = target.clone();
            std::thread::spawn(move || {
                for j in 0..10 {
                    let payload = format!(r#"{{"worker":{i},"iter":{j}}}"#);
                    mpt_xbrd::time_util::write_atomic(&p, payload.as_bytes())
                        .expect("atomic write");
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let raw = std::fs::read_to_string(&target).unwrap();
    let parsed: Value = serde_json::from_str(&raw).expect("valid final JSON");
    assert!(parsed.get("worker").is_some());
}
