//! HTTP, TCP, Energy Server, and ADB probes matching legacy SmartBird facade behavior.

use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::net::TcpStream;

use crate::common::{has_same_dashboard_origin, is_required_check};
use crate::model::{
    FacadeSettings, ParsedStatus, RuntimeSettings, TelemetryPoint, build_uri, read_bool, read_f64,
    read_i32, read_str, safe_uri_string,
};
use crate::process::{ProcessRunError, run_command};
use crate::redaction::{redact_adb_output, redact_json_value, redact_mpt, redact_sensitive, trim_single_line};

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub id: String,
    pub label: String,
    pub ok: bool,
    pub message: String,
    pub uri: Option<String>,
    pub required: bool,
}

impl CheckResult {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "ok": self.ok,
            "message": self.message,
            "uri": self.uri,
            "required": self.required
        })
    }
}

#[derive(Debug, Clone)]
pub struct ServiceJsonResult {
    pub source: String,
    pub ok: bool,
    pub status_code: u16,
    pub uri: String,
    pub message: String,
    pub json: Option<Value>,
}

impl ServiceJsonResult {
    pub fn to_json(&self) -> Value {
        json!({
            "source": self.source,
            "ok": self.ok,
            "statusCode": self.status_code,
            "uri": self.uri,
            "message": self.message
        })
    }
}

pub fn build_http_client() -> anyhow::Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_millis(1200))
        .timeout(Duration::from_millis(1400))
        .build()?)
}

pub async fn get_service_json(
    client: &Client,
    base_url: &str,
    path: &str,
    source: &str,
    timeout: Duration,
) -> ServiceJsonResult {
    let uri = match build_uri(base_url, path) {
        Ok(u) => u,
        Err(err) => {
            return ServiceJsonResult {
                source: source.to_string(),
                ok: false,
                status_code: 0,
                uri: safe_uri_string(base_url, path),
                message: redact_mpt(&err.to_string()),
                json: None,
            };
        }
    };
    let uri_str = uri.to_string();

    let response = match tokio::time::timeout(timeout, client.get(uri).send()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => {
            return ServiceJsonResult {
                source: source.to_string(),
                ok: false,
                status_code: 0,
                uri: uri_str,
                message: redact_mpt(&err.to_string()),
                json: None,
            };
        }
        Err(_) => {
            return ServiceJsonResult {
                source: source.to_string(),
                ok: false,
                status_code: 0,
                uri: uri_str,
                message: "Timed out while querying SmartBird service.".to_string(),
                json: None,
            };
        }
    };

    let final_url = response.url().to_string();
    if !has_same_dashboard_origin(base_url, &final_url) {
        return ServiceJsonResult {
            source: source.to_string(),
            ok: false,
            status_code: response.status().as_u16(),
            uri: uri_str,
            message: "cross-origin-response: SmartBird refused cross-origin response.".to_string(),
            json: None,
        };
    }

    let status = response.status();
    let ok = status.is_success();
    let raw_text = match tokio::time::timeout(timeout, response.text()).await {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => e.to_string(),
        Err(_) => {
            return ServiceJsonResult {
                source: source.to_string(),
                ok: false,
                status_code: status.as_u16(),
                uri: uri_str,
                message: "Timed out while reading SmartBird response body.".to_string(),
                json: None,
            };
        }
    };

    let redacted_text = redact_sensitive(&raw_text);
    let parsed_json = if redacted_text.trim().is_empty() {
        None
    } else {
        match serde_json::from_str::<Value>(&redacted_text) {
            Ok(v) => Some(redact_json_value(&v)),
            Err(_) => Some(json!({ "text": trim_single_line(&redacted_text, 600) })),
        }
    };

    ServiceJsonResult {
        source: source.to_string(),
        ok,
        status_code: status.as_u16(),
        uri: uri_str,
        message: trim_single_line(&redacted_text, 600),
        json: parsed_json,
    }
}

pub async fn probe_http_check(
    client: &Client,
    base_url: &str,
    path: &str,
    id: &str,
    label: &str,
) -> (CheckResult, Option<Value>) {
    if base_url.trim().is_empty() {
        return (
            CheckResult {
                id: id.to_string(),
                label: label.to_string(),
                ok: false,
                message: "Endpoint is not configured.".to_string(),
                uri: None,
                required: true,
            },
            None,
        );
    }

    let res = get_service_json(
        client,
        base_url,
        path,
        id,
        Duration::from_millis(1200),
    )
    .await;
    let message = if res.status_code > 0 {
        if res.ok {
            format!("HTTP {}: source endpoint reachable.", res.status_code)
        } else {
            format!("HTTP {}: {}", res.status_code, res.message)
        }
    } else {
        res.message.clone()
    };

    (
        CheckResult {
            id: id.to_string(),
            label: label.to_string(),
            ok: res.ok,
            message,
            uri: Some(res.uri),
            required: true,
        },
        res.json,
    )
}

pub async fn check_energy_server(
    client: &Client,
    options: &FacadeSettings,
) -> (CheckResult, Option<bool>, Option<String>) {
    let response = get_service_json(
        client,
        &options.energy_status_base(),
        &options.energy_status_path,
        "energy-status",
        Duration::from_millis(1200),
    )
    .await;

    let status_obj = response.json.as_ref().and_then(Value::as_object);
    let online = response.ok
        && status_obj
            .and_then(|o| read_bool(o, "online"))
            .unwrap_or(false);
    let configured_url = status_obj
        .and_then(|o| read_str(o, "url"))
        .unwrap_or_else(|| options.energy_server_base_url.clone());
    let error = status_obj.and_then(|o| read_str(o, "error"));

    let message = if online {
        format!("Energy Server online at {configured_url}.")
    } else if let Some(err) = error.filter(|s| !s.trim().is_empty()) {
        err
    } else {
        response.message
    };

    (
        CheckResult {
            id: "energy-server.status".to_string(),
            label: "Energy Server".to_string(),
            ok: online,
            message,
            uri: Some(response.uri),
            required: true,
        },
        Some(online),
        Some(configured_url),
    )
}

impl FacadeSettings {
    fn energy_status_base(&self) -> String {
        self.base_url.clone()
    }
}

pub async fn check_adb(options: &FacadeSettings) -> CheckResult {
    if options.adb_path.trim().is_empty() {
        return CheckResult {
            id: "adb.devices".to_string(),
            label: "ADB devices".to_string(),
            ok: false,
            message: "尚未配置 ADB 工具路径，可在“环境与配置”中填写后重试。".to_string(),
            uri: None,
            required: true,
        };
    }

    match run_command(&options.adb_path, &["devices"], Duration::from_secs(3)).await {
        Ok(out) => {
            let stdout = trim_single_line(&redact_adb_output(&out.stdout), 600);
            let stderr = trim_single_line(&redact_mpt(&out.stderr), 600);
            let ok = out.exit_code == 0;
            let message = if ok {
                if stdout.is_empty() {
                    "Command completed.".to_string()
                } else {
                    stdout
                }
            } else if stderr.is_empty() {
                format!("Exited with code {}.", out.exit_code)
            } else {
                stderr
            };
            CheckResult {
                id: "adb.devices".to_string(),
                label: "ADB devices".to_string(),
                ok,
                message,
                uri: Some(options.adb_path.clone()),
                required: true,
            }
        }
        Err(ProcessRunError::NotFound) => CheckResult {
            id: "adb.devices".to_string(),
            label: "ADB devices".to_string(),
            ok: false,
            message: "当前尚未检测到可用的 ADB 工具，可在“环境与配置”中指定本机 adb 路径后重试。"
                .to_string(),
            uri: Some(options.adb_path.clone()),
            required: true,
        },
        Err(ProcessRunError::TimedOut) => CheckResult {
            id: "adb.devices".to_string(),
            label: "ADB devices".to_string(),
            ok: false,
            message: format!("{} timed out after 3s.", options.adb_path),
            uri: Some(options.adb_path.clone()),
            required: true,
        },
        Err(ProcessRunError::Io(msg)) => CheckResult {
            id: "adb.devices".to_string(),
            label: "ADB devices".to_string(),
            ok: false,
            message: redact_mpt(&msg),
            uri: Some(options.adb_path.clone()),
            required: true,
        },
    }
}

pub async fn test_tcp(label: &str, host: &str, port: i32) -> (String, bool, String) {
    let addr = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    match tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(&addr)).await {
        Ok(Ok(_stream)) => (label.to_string(), true, format!("{label}：可达")),
        _ => (label.to_string(), false, format!("{label}：不可达")),
    }
}

pub async fn test_energy_handshake(client: &Client, base_url: &str) -> (String, bool, String) {
    let Ok(uri) = build_uri(base_url, "/handshake") else {
        return ("Energy Server".to_string(), false, "Energy Server：不可达".to_string());
    };
    match tokio::time::timeout(Duration::from_secs(2), client.get(uri).send()).await {
        Ok(Ok(resp)) => {
            let code = resp.status().as_u16();
            (
                "Energy Server".to_string(),
                resp.status().is_success(),
                format!("Energy Server：HTTP {code}"),
            )
        }
        _ => ("Energy Server".to_string(), false, "Energy Server：不可达".to_string()),
    }
}

pub async fn test_adb_serial(adb_path: &str, serial: &str) -> bool {
    match run_command(
        adb_path,
        &["-s", serial, "get-state"],
        Duration::from_secs(3),
    )
    .await
    {
        Ok(out) => out.exit_code == 0 && out.stdout.trim().eq_ignore_ascii_case("device"),
        Err(_) => false,
    }
}

pub fn summarize_degraded(checks: &[CheckResult]) -> String {
    let failed: Vec<String> = checks
        .iter()
        .filter(|c| !c.ok && c.required && is_required_check(&c.id))
        .map(|c| format!("{}: {}", c.label, c.message))
        .collect();
    if failed.is_empty() {
        "SmartBird dependencies are reachable.".to_string()
    } else {
        failed.join("; ")
    }
}

pub fn limit_events(json: Option<&Value>, limit: i32) -> (Vec<Value>, usize, bool) {
    let slice: &[Value] = match json {
        Some(Value::Array(items)) => items.as_slice(),
        Some(Value::Object(obj)) => obj
            .get("events")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        _ => &[],
    };
    let total = slice.len();
    let keep = limit.max(1) as usize;
    let start = total.saturating_sub(keep);
    let limited: Vec<Value> = slice[start..].to_vec();
    let truncated = total > limited.len();
    (limited, total, truncated)
}

/// Extracts optional historical telemetry points if `/api/status` returns an array under
/// `history`, `samples`, `points`, or `series`.
pub fn extract_embedded_history(status_json: Option<&Value>) -> Vec<TelemetryPoint> {
    let Some(obj) = status_json.and_then(Value::as_object) else {
        return Vec::new();
    };
    let arr = ["history", "samples", "points", "series"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(m) = item.as_object() else {
            continue;
        };
        let ts = read_str(m, "timestamp")
            .or_else(|| read_str(m, "ts"))
            .or_else(|| read_str(m, "time"))
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
        let cooling_enabled = read_bool(m, "coolingEnabled")
            .or_else(|| read_bool(m, "cooling_enabled"))
            .or_else(|| match read_i32(m, "last_key").or_else(|| read_i32(m, "key")) {
                Some(1) => Some(true),
                Some(0) => Some(false),
                _ => None,
            });
        let point = TelemetryPoint {
            timestamp: ts,
            surface_c: read_f64(m, "surfaceC").or_else(|| read_f64(m, "surface_c")),
            dew_point_c: read_f64(m, "dewPointC").or_else(|| read_f64(m, "dew_point_c")),
            off_threshold_c: read_f64(m, "offThresholdC")
                .or_else(|| read_f64(m, "off_threshold_c")),
            on_threshold_c: read_f64(m, "onThresholdC").or_else(|| read_f64(m, "on_threshold_c")),
            cooling_enabled,
            client_count: read_i32(m, "clientCount")
                .or_else(|| read_i32(m, "client_count"))
                .unwrap_or(0),
            mode: read_str(m, "mode").unwrap_or_else(|| "unknown".to_string()),
            energy_online: read_bool(m, "energyOnline").or_else(|| read_bool(m, "energy_online")),
            ambient_c: read_f64(m, "ambientC").or_else(|| read_f64(m, "ambient_c")),
            humidity_rh: read_f64(m, "humidityRh")
                .or_else(|| read_f64(m, "humidity_rh"))
                .or_else(|| read_f64(m, "rh")),
        };
        if point.surface_c.is_some()
            || point.dew_point_c.is_some()
            || point.off_threshold_c.is_some()
            || point.on_threshold_c.is_some()
            || point.cooling_enabled.is_some()
        {
            out.push(point);
        }
    }
    out
}

pub fn build_settings_test_summary(
    has_amap_key: bool,
    has_smtp_password: bool,
    settings: &RuntimeSettings,
    tcp_smartbird: (String, bool, String),
    adb_summary: (String, bool, String),
    energy_summary: Option<(String, bool, String)>,
    smtp_summary: Option<(String, bool, String)>,
) -> Value {
    let mut parts = vec![tcp_smartbird.2.clone(), adb_summary.2.clone()];
    let mut checks = vec![
        json!({ "id": "smartbird.tcp", "label": tcp_smartbird.0, "ok": tcp_smartbird.1, "message": tcp_smartbird.2 }),
        json!({ "id": "adb.serials", "label": adb_summary.0, "ok": adb_summary.1, "message": adb_summary.2 }),
    ];

    if let Some((label, ok, msg)) = energy_summary {
        parts.push(msg.clone());
        checks.push(json!({ "id": "energy-server.handshake", "label": label, "ok": ok, "message": msg }));
    }

    let amap_msg = if has_amap_key {
        "高德天气：密钥已配置"
    } else {
        "高德天气：未配置密钥"
    };
    parts.push(amap_msg.to_string());
    checks.push(json!({ "id": "amap.key", "label": "高德天气", "ok": has_amap_key, "message": amap_msg }));

    if settings.notifications_enabled {
        match smtp_summary {
            Some((label, ok, msg)) => {
                parts.push(msg.clone());
                checks.push(json!({ "id": "smtp.tcp", "label": label, "ok": ok, "message": msg }));
            }
            None if !has_smtp_password => {
                let msg = "邮件通知：缺少密码";
                parts.push(msg.to_string());
                checks.push(json!({ "id": "smtp.tcp", "label": "邮件通知", "ok": false, "message": msg }));
            }
            None => {}
        }
    }

    json!({
        "moduleId": crate::common::MODULE_ID,
        "summary": parts.join(" · "),
        "checks": checks
    })
}

pub fn status_telemetry_json(
    parsed: Option<&ParsedStatus>,
    energy_online: Option<bool>,
    energy_url: Option<&str>,
    checked_at: DateTime<Utc>,
) -> Value {
    match parsed {
        Some(p) => json!({
            "online": true,
            "mode": p.mode,
            "enabled": p.enabled,
            "coolingEnabled": p.cooling_enabled,
            "surfaceC": p.surface_c,
            "dewPointC": p.dew_point_c,
            "offThresholdC": p.off_threshold_c,
            "onThresholdC": p.on_threshold_c,
            "ambientC": p.ambient_c,
            "humidityRh": p.humidity_rh,
            "clientCount": p.client_count,
            "uptimeSec": p.uptime_sec,
            "energyOnline": energy_online,
            "energyUrl": energy_url,
            "checkedAt": checked_at.to_rfc3339()
        }),
        None => json!({
            "online": false,
            "mode": "unknown",
            "enabled": null,
            "coolingEnabled": null,
            "surfaceC": null,
            "dewPointC": null,
            "offThresholdC": null,
            "onThresholdC": null,
            "ambientC": null,
            "humidityRh": null,
            "clientCount": 0,
            "uptimeSec": null,
            "energyOnline": energy_online,
            "energyUrl": energy_url,
            "checkedAt": checked_at.to_rfc3339()
        }),
    }
}
