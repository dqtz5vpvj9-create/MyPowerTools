//! Deterministic backend tests using temporary fixtures and ephemeral loopback servers.
//! Zero live device calls, zero home-directory access, zero external network calls.

use std::fs;
use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::common::{
    CANONICAL_BASE_URL, CANONICAL_SCHEDULED_TASK_NAME, error_codes, has_same_dashboard_origin,
    is_supported_dashboard_url, is_valid_local_energy_url, normalize_dashboard_url,
};
use crate::model::{
    AMAP_SECRET_NAME, Layout, ParsedStatus, RuntimeSettings, SMTP_SECRET_NAME,
    validate_runtime_settings,
};
use crate::probe::{
    build_http_client, extract_embedded_history, get_service_json, limit_events, probe_http_check,
    test_energy_handshake, test_tcp,
};
use crate::process::{ProcessRunError, run_command};
use crate::redaction::{redact_adb_output, redact_mpt, redact_sensitive};
use crate::state::shared_state;
use crate::store::{
    load_runtime_settings_state, read_secret, save_runtime_settings,
};
use crate::{execute, run};

async fn spawn_http_server(
    status_line: &'static str,
    content_type: &'static str,
    body: String,
    extra_headers: Vec<(String, String)>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let mut headers = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in extra_headers {
                headers.push_str(&format!("{k}: {v}\r\n"));
            }
            headers.push_str("\r\n");
            let _ = socket.write_all(headers.as_bytes()).await;
            let _ = socket.write_all(body.as_bytes()).await;
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn facade_schema_marks_canonical_base_url_and_task_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    let result = execute(tmp.path(), "smartbird-thermostat.settings.schema", json!({}))
        .await
        .unwrap();
    let props = result["schema"]["properties"].as_object().unwrap();

    for (key, expected) in [
        ("baseUrl", CANONICAL_BASE_URL),
        ("scheduledTaskName", CANONICAL_SCHEDULED_TASK_NAME),
    ] {
        let prop = props[key].as_object().unwrap();
        assert_eq!(prop["const"].as_str(), Some(expected));
        assert_eq!(prop["default"].as_str(), Some(expected));
        assert_eq!(prop["readOnly"].as_bool(), Some(true));
    }
}

#[tokio::test]
async fn facade_config_save_rejects_noncanonical_and_unconfirmed_and_persists_valid() {
    let tmp = tempfile::tempdir().unwrap();

    let err = execute(
        tmp.path(),
        "smartbird-thermostat.config.save",
        json!({ "baseUrl": "https://example.com/thermostat" }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains(error_codes::VALIDATION_FAILED));
    assert!(err.contains("baseUrl is fixed"));
    assert!(err.contains(CANONICAL_BASE_URL));

    let err = execute(
        tmp.path(),
        "smartbird-thermostat.config.save",
        json!({
            "baseUrl": "http://localhost:19002",
            "scheduledTaskName": "SmartBirdThermostat-Other",
            "statusPath": "no-leading-slash",
            "targetTemperatureC": 125
        }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains(CANONICAL_BASE_URL));
    assert!(err.contains(CANONICAL_SCHEDULED_TASK_NAME));
    assert!(err.contains("statusPath must start with '/'"));
    assert!(err.contains("targetTemperatureC must be between 0 and 120"));

    let unconfirmed = execute(
        tmp.path(),
        "smartbird-thermostat.config.save",
        json!({ "confirmed": false, "targetTemperatureC": 50 }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(unconfirmed.contains(error_codes::VALIDATION_FAILED));

    let saved = execute(
        tmp.path(),
        "smartbird-thermostat.config.save",
        json!({
            "confirmed": true,
            "baseUrl": CANONICAL_BASE_URL,
            "scheduledTaskName": CANONICAL_SCHEDULED_TASK_NAME,
            "statusPath": "/api/custom-status",
            "targetTemperatureC": 52.5,
            "pollIntervalSeconds": 45,
            "eventLimit": 40,
            "notifyOnAlarm": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(saved["saved"].as_bool(), Some(true));
    assert_eq!(saved["config"]["statusPath"].as_str(), Some("/api/custom-status"));
    assert_eq!(saved["config"]["targetTemperatureC"].as_f64(), Some(52.5));

    let loaded = execute(tmp.path(), "smartbird-thermostat.config.get", json!({}))
        .await
        .unwrap();
    assert_eq!(
        loaded["localConfig"]["baseUrl"].as_str(),
        Some(CANONICAL_BASE_URL)
    );
    assert_eq!(
        loaded["localConfig"]["scheduledTaskName"].as_str(),
        Some(CANONICAL_SCHEDULED_TASK_NAME)
    );
    assert_eq!(
        loaded["localConfig"]["statusPath"].as_str(),
        Some("/api/custom-status")
    );
    assert_eq!(loaded["localConfig"]["eventLimit"].as_i64(), Some(40));
    assert_eq!(loaded["localConfig"]["notifyOnAlarm"].as_bool(), Some(false));
}

#[tokio::test]
async fn runtime_settings_save_keeps_secrets_out_of_config_files() {
    let tmp = tempfile::tempdir().unwrap();
    let res = execute(
        tmp.path(),
        "smartbird-thermostat.settings.save",
        json!({
            "confirmed": true,
            "settings": {
                "serviceHost": "127.0.0.1",
                "servicePort": 19002,
                "smartBirdHost": "0.0.0.0",
                "smartBirdPort": 19001,
                "adbSerials": "my-phone",
                "loopSec": 15,
                "notificationsEnabled": true,
                "smtpRecipients": "ops@example.com; dev@example.com"
            },
            "amapKey": "super-secret-amap",
            "smtpPassword": "super-secret-smtp"
        }),
    )
    .await
    .unwrap();

    assert_eq!(res["saved"].as_bool(), Some(true));
    assert_eq!(res["thermostatTaskRestarted"].as_bool(), Some(false));
    assert_eq!(res["hasAmapKey"].as_bool(), Some(true));
    assert_eq!(res["hasSmtpPassword"].as_bool(), Some(true));

    let serialized = res.to_string();
    assert!(!serialized.contains("super-secret-amap"));
    assert!(!serialized.contains("super-secret-smtp"));

    let layout = Layout::from_root(tmp.path());
    let settings_text = fs::read_to_string(&layout.runtime_settings_path).unwrap();
    let notify_text = fs::read_to_string(&layout.notification_config_path).unwrap();
    assert!(!settings_text.contains("super-secret-amap"));
    assert!(!notify_text.contains("super-secret-smtp"));

    let notify_json: Value = serde_json::from_str(&notify_text).unwrap();
    assert_eq!(notify_json["password"].as_str(), Some(""));
    assert_eq!(
        notify_json["recipients"],
        json!(["ops@example.com", "dev@example.com"])
    );

    // Delete only amap key; smtp password must remain.
    let after_del = execute(
        tmp.path(),
        "smartbird-thermostat.settings.save",
        json!({
            "confirmed": true,
            "settings": { "adbSerials": "my-phone", "loopSec": 15 },
            "amapKey": ""
        }),
    )
    .await
    .unwrap();
    assert_eq!(after_del["hasAmapKey"].as_bool(), Some(false));
    assert_eq!(after_del["hasSmtpPassword"].as_bool(), Some(true));
    assert_eq!(read_secret(&layout, AMAP_SECRET_NAME), None);
    assert_eq!(
        read_secret(&layout, SMTP_SECRET_NAME).as_deref(),
        Some("super-secret-smtp")
    );
}

#[test]
fn invalid_runtime_settings_preserve_existing_files() {
    let tmp = tempfile::tempdir().unwrap();
    let layout = Layout::from_root(tmp.path());
    let valid = RuntimeSettings::default();
    save_runtime_settings(&layout, &valid, None, None).unwrap();

    let before_settings = fs::read_to_string(&layout.runtime_settings_path).unwrap();
    let before_notify = fs::read_to_string(&layout.notification_config_path).unwrap();

    let invalid_cases = vec![
        RuntimeSettings { weather_refresh_sec: -1.0, ..valid.clone() },
        RuntimeSettings { weather_refresh_sec: 0.0, ..valid.clone() },
        RuntimeSettings { amap_timeout_sec: 0.0, ..valid.clone() },
        RuntimeSettings { notification_monitor_sec: 0.0, ..valid.clone() },
        RuntimeSettings { notification_cooldown_sec: -1.0, ..valid.clone() },
        RuntimeSettings { notification_expected_min_devices: -1, ..valid.clone() },
        RuntimeSettings { loop_sec: f64::NAN, ..valid.clone() },
        RuntimeSettings { default_ambient_c: f64::INFINITY, ..valid.clone() },
        RuntimeSettings { service_port: -1, ..valid.clone() },
        RuntimeSettings { service_host: "192.168.1.2".to_string(), ..valid.clone() },
        RuntimeSettings {
            energy_server_enabled: true,
            energy_server_url: "http://127.0.0.1:18988/sub".to_string(),
            ..valid.clone()
        },
        RuntimeSettings {
            energy_server_enabled: true,
            energy_server_url: "https://example.com/".to_string(),
            ..valid.clone()
        },
        RuntimeSettings { energy_backend: "serial".to_string(), ..valid.clone() },
        RuntimeSettings { usb_meter_selector_mode: "regex".to_string(), ..valid.clone() },
    ];

    for bad in invalid_cases {
        assert!(validate_runtime_settings(&bad).is_err());
        assert!(save_runtime_settings(&layout, &bad, None, None).is_err());
        assert_eq!(
            fs::read_to_string(&layout.runtime_settings_path).unwrap(),
            before_settings
        );
        assert_eq!(
            fs::read_to_string(&layout.notification_config_path).unwrap(),
            before_notify
        );
    }

    let state = load_runtime_settings_state(&layout).unwrap();
    assert_eq!(state.settings.service_port, 19002);
}

#[tokio::test]
async fn status_parser_and_ephemeral_http_probe_parse_real_shape_and_reject_redirect() {
    let body = json!({
        "enabled": true,
        "mode": "dewpoint_protection",
        "last_key": 0,
        "last_decision": {
            "surface_c": 29.317066,
            "dew_point_c": 27.123174,
            "off_threshold_c": 32.123174,
            "on_threshold_c": 36.123174
        },
        "switch": {
            "desired_key": 0,
            "reported_key": 0,
            "client_count": 1
        },
        "service": { "uptime_sec": 110551 },
        "history": [
            {
                "timestamp": "2026-12-26T04:00:00Z",
                "surface_c": 28.9,
                "dew_point_c": 27.0,
                "off_threshold_c": 32.0,
                "on_threshold_c": 36.0,
                "last_key": 1,
                "client_count": 1,
                "mode": "dewpoint_protection"
            }
        ]
    })
    .to_string();

    let url = spawn_http_server("200 OK", "application/json", body, vec![]).await;
    let client = build_http_client().unwrap();
    let (check, json_opt) = probe_http_check(
        &client,
        &url,
        "/api/status",
        "smartbird.status",
        "SmartBird HTTP status",
    )
    .await;
    assert!(check.ok);
    let parsed = ParsedStatus::from_status_json(json_opt.as_ref().unwrap()).unwrap();
    assert_eq!(parsed.mode, "dewpoint_protection");
    assert_eq!(parsed.cooling_enabled, Some(false));
    assert_eq!(parsed.client_count, 1);
    assert!((parsed.surface_c.unwrap() - 29.317066).abs() < 1e-6);
    assert_eq!(parsed.uptime_sec, Some(110551.0));

    let embedded = extract_embedded_history(json_opt.as_ref());
    assert_eq!(embedded.len(), 1);
    assert_eq!(embedded[0].cooling_enabled, Some(true));
    assert_eq!(embedded[0].surface_c, Some(28.9));

    // Redirect to another loopback port must NOT be followed.
    let target = spawn_http_server(
        "200 OK",
        "application/json",
        r#"{"mode":"hijacked"}"#.to_string(),
        vec![],
    )
    .await;
    let redirector = spawn_http_server(
        "302 Found",
        "text/plain",
        String::new(),
        vec![("Location".to_string(), format!("{target}/api/status"))],
    )
    .await;
    let redir_res = get_service_json(
        &client,
        &redirector,
        "/api/status",
        "smartbird.status",
        Duration::from_secs(2),
    )
    .await;
    assert!(!redir_res.ok);
    assert_eq!(redir_res.status_code, 302);
}

#[test]
fn events_limit_and_redaction_match_legacy_contract() {
    let raw = json!({
        "events": (0..10).map(|i| json!({"id": i})).collect::<Vec<_>>()
    });
    let (limited, total, truncated) = limit_events(Some(&raw), 3);
    assert_eq!(total, 10);
    assert!(truncated);
    assert_eq!(limited.len(), 3);
    assert_eq!(limited[0]["id"].as_i64(), Some(7));
    assert_eq!(limited[2]["id"].as_i64(), Some(9));

    let sample = "sensor=VIRTUAL-SKIN@192.168.29.79:35559 dashboard=http://127.0.0.1:19002 {\"adb_serial\": \"usb-device-serial,10.33.0.243:5555\"}";
    let redacted = redact_sensitive(sample);
    assert!(!redacted.contains("192.168.29.79"));
    assert!(!redacted.contains("10.33.0.243"));
    assert!(!redacted.contains("usb-device-serial"));
    assert!(redacted.contains("<device-endpoint>"));
    assert!(redacted.contains("<adb-device-list>"));
    assert!(redacted.contains("127.0.0.1:19002"));

    let mpt = redact_mpt("token=abc123 secret=hidden password=hunter2 authorization=Bearer sample mpt://pair/XYZ123");
    assert!(!mpt.contains("abc123"));
    assert!(!mpt.contains("hidden"));
    assert!(!mpt.contains("hunter2"));
    assert!(!mpt.contains("sample"));
    assert!(!mpt.contains("XYZ123"));
    assert!(mpt.contains("mpt://connection/****"));

    let adb = redact_adb_output("List of devices attached\nABCDEF123\tdevice\n10.0.0.8:5555\toffline\n");
    assert!(adb.contains("List of devices attached"));
    assert!(adb.contains("<adb-device-1>\tdevice"));
    assert!(adb.contains("<adb-device-2>\toffline"));
    assert!(!adb.contains("ABCDEF123"));
    assert!(!adb.contains("10.0.0.8"));
}

#[tokio::test]
async fn logs_self_test_and_snapshot_work_offline_without_live_install() {
    let tmp = tempfile::tempdir().unwrap();
    let custom_service_log = tmp.path().join("service.log");
    fs::write(
        &custom_service_log,
        "2026-12-26T00:00:00Z sensor=192.168.29.79:35559 token=topsecret ok\n",
    )
    .unwrap();

    execute(
        tmp.path(),
        "smartbird-thermostat.config.save",
        json!({
            "confirmed": true,
            "serviceLogPath": custom_service_log.to_string_lossy()
        }),
    )
    .await
    .unwrap();

    let logs = execute(tmp.path(), "smartbird-thermostat.logs.summary", json!({}))
        .await
        .unwrap();
    assert_eq!(logs["state"].as_str(), Some("ready"));
    assert_eq!(logs["sourceServiceLog"]["exists"].as_bool(), Some(true));
    let tail = logs["sourceServiceLog"]["tail"].as_str().unwrap();
    assert!(tail.contains("<device-endpoint>"));
    assert!(!tail.contains("192.168.29.79"));
    assert!(!tail.contains("topsecret"));

    let self_test = execute(tmp.path(), "smartbird-thermostat.self-test", json!({}))
        .await
        .unwrap();
    assert_eq!(self_test["settingsSchema"].as_str(), Some("available"));
    assert_eq!(
        self_test["scheduledTaskName"].as_str(),
        Some(CANONICAL_SCHEDULED_TASK_NAME)
    );
    assert!(!self_test["redaction"].as_str().unwrap().contains("hunter2"));

    let snapshot = execute(tmp.path(), "smartbird-thermostat.snapshot.get", json!({}))
        .await
        .unwrap();
    assert_eq!(snapshot["networkChecked"].as_bool(), Some(false));
    assert!(snapshot["status"].is_null());
    assert_eq!(snapshot["history"], json!([]));
}

#[tokio::test]
async fn privileged_task_commands_refuse_outside_installed_layout_and_history_is_isolated() {
    let tmp1 = tempfile::tempdir().unwrap();
    let tmp2 = tempfile::tempdir().unwrap();

    for cmd in [
        "smartbird-thermostat.service.restart",
        "smartbird-thermostat.service.start",
        "smartbird-thermostat.energy.start",
        "smartbird-thermostat.energy.stop",
    ] {
        let err = execute(tmp1.path(), cmd, json!({ "confirmed": true }))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(error_codes::RUNTIME_UNAVAILABLE), "{cmd}: {err}");
    }

    let s1 = shared_state(tmp1.path());
    let s2 = shared_state(tmp2.path());
    let p = ParsedStatus {
        mode: "dewpoint_protection".to_string(),
        enabled: Some(true),
        cooling_enabled: Some(true),
        surface_c: Some(36.2),
        dew_point_c: Some(25.0),
        off_threshold_c: Some(30.0),
        on_threshold_c: Some(34.0),
        ambient_c: None,
        humidity_rh: None,
        client_count: 1,
        uptime_sec: Some(10.0),
    };
    s1.record_point(p.to_point(Utc::now(), Some(true)));
    assert_eq!(s1.history().len(), 1);
    assert_eq!(s2.history().len(), 0);

    let err = execute(
        tmp1.path(),
        "smartbird-thermostat.history.clear",
        json!({ "confirmed": false }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains(error_codes::VALIDATION_FAILED));
    assert_eq!(s1.history().len(), 1);

    execute(
        tmp1.path(),
        "smartbird-thermostat.history.clear",
        json!({ "confirmed": true }),
    )
    .await
    .unwrap();
    assert_eq!(s1.history().len(), 0);
}

#[tokio::test]
async fn run_validates_unit_and_exits_cleanly_on_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();

    let err = run(tmp.path().to_path_buf(), "bogus.unit".to_string(), cancel.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains(error_codes::NOT_FOUND));

    let root = tmp.path().to_path_buf();
    let c2 = cancel.clone();
    let handle = tokio::spawn(async move {
        run(root, "smartbird-thermostat.service".to_string(), c2).await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel.cancel();
    let res = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(res.is_ok());
}

#[tokio::test]
async fn process_timeout_terminates_child_and_tcp_handshake_probes_work() {
    let err = if cfg!(windows) {
        run_command(
            "powershell.exe",
            &["-NoProfile", "-Command", "Start-Sleep -Seconds 30"],
            Duration::from_millis(200),
        )
        .await
    } else {
        run_command("/bin/sh", &["-c", "exec sleep 30"], Duration::from_millis(200)).await
    };
    assert!(matches!(err, Err(ProcessRunError::TimedOut)));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port() as i32;
    let accept_task = tokio::spawn(async move {
        let _ = listener.accept().await;
    });
    let (_, ok, msg) = test_tcp("SmartBird TCP", "127.0.0.1", port).await;
    assert!(ok);
    assert!(msg.contains("可达"));
    let _ = accept_task.await;

    let energy_url = spawn_http_server("200 OK", "application/json", r#"{"ok":true}"#.to_string(), vec![]).await;
    let client = build_http_client().unwrap();
    let (_, ok, msg) = test_energy_handshake(&client, &energy_url).await;
    assert!(ok);
    assert!(msg.contains("200"));
}

#[test]
fn common_url_validation_matches_legacy_origin_rules() {
    assert!(is_supported_dashboard_url("http://127.0.0.1:19002/"));
    assert!(is_supported_dashboard_url("http://127.0.0.1:19003/ui?range=24h"));
    assert!(!is_supported_dashboard_url("http://localhost:19002/"));
    assert!(!is_supported_dashboard_url("https://127.0.0.1:19002/"));
    assert!(!is_supported_dashboard_url("http://user:pw@127.0.0.1:19002/"));
    assert!(!is_supported_dashboard_url("http://127.0.0.1:0/"));
    assert_eq!(
        normalize_dashboard_url("http://localhost:19002/alternate"),
        "http://127.0.0.1:19002/"
    );
    assert!(has_same_dashboard_origin(
        "http://127.0.0.1:19002/",
        "http://127.0.0.1:19002/api/status"
    ));
    assert!(!has_same_dashboard_origin(
        "http://127.0.0.1:19002/",
        "http://127.0.0.1:18988/api/status"
    ));
    assert!(is_valid_local_energy_url("http://127.0.0.1:18988"));
    assert!(is_valid_local_energy_url("http://127.0.0.1:18988/"));
    assert!(!is_valid_local_energy_url("http://127.0.0.1:18988/api"));
    assert!(!is_valid_local_energy_url("http://127.0.0.1:18988/?a=1"));
    assert!(!is_valid_local_energy_url("https://127.0.0.1:18988/"));
}
