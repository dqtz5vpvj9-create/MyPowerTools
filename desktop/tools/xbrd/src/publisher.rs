use std::time::Duration;

use anyhow::{Result, bail};
use reqwest::{Client, Method};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::settings::read_router_token_env;
use crate::time_util::{redact_sensitive, truncate_chars};

pub const MAX_LOG_LINES: u64 = 1000;
const MAX_BODY_CHARS: usize = 4000;

/// Client for the router publisher API (`CONTRACT.md` §6.1 / §6.2).
/// Supports read-only queries and capability-gated control plane endpoints.
pub struct PublisherClient {
    http: Client,
    timeout: Duration,
    router_token: Option<String>,
}

impl PublisherClient {
    pub fn new(timeout: Duration, router_token: Option<String>) -> Result<Self> {
        let http = Client::builder().use_rustls_tls().build()?;
        Ok(Self {
            http,
            timeout: if timeout.is_zero() {
                Duration::from_secs(5)
            } else {
                timeout
            },
            router_token: router_token.or_else(read_router_token_env),
        })
    }

    pub async fn get_health(&self, publisher_url: &str) -> Value {
        self.get_health_with_cancel(publisher_url, None).await
    }

    pub async fn get_health_with_cancel(
        &self,
        publisher_url: &str,
        cancel: Option<&CancellationToken>,
    ) -> Value {
        let endpoint = build_endpoint(publisher_url, "/health");
        let safe_endpoint = self.redact(&endpoint);
        match self.send_with_cancel(Method::GET, &endpoint, cancel).await {
            Ok((status, body)) if (200..300).contains(&status) => {
                parse_health(&body, &safe_endpoint)
            }
            Ok((status, _)) => json!({
                "ok": false,
                "endpoint": safe_endpoint,
                "httpStatus": status,
                "error": format!("发布器返回 HTTP {status}，请检查服务状态。"),
            }),
            Err(err) => json!({
                "ok": false,
                "endpoint": safe_endpoint,
                "error": err,
            }),
        }
    }

    pub async fn get_sources(&self, publisher_url: &str) -> Value {
        self.get_sources_with_cancel(publisher_url, None).await
    }

    pub async fn get_sources_with_cancel(
        &self,
        publisher_url: &str,
        cancel: Option<&CancellationToken>,
    ) -> Value {
        let endpoint = build_endpoint(publisher_url, "/api/v1/sources");
        let safe_endpoint = self.redact(&endpoint);
        match self.send_with_cancel(Method::GET, &endpoint, cancel).await {
            Ok((status, body)) if (200..300).contains(&status) => {
                parse_sources(&body, &safe_endpoint)
            }
            Ok((status, _)) => json!({
                "ok": false,
                "endpoint": safe_endpoint,
                "httpStatus": status,
                "sources": [],
                "error": format!("发布器返回 HTTP {status}，请检查服务状态。"),
            }),
            Err(err) => json!({
                "ok": false,
                "endpoint": safe_endpoint,
                "sources": [],
                "error": err,
            }),
        }
    }

    pub async fn get_panel(&self, publisher_url: &str) -> Value {
        self.get_panel_with_cancel(publisher_url, None).await
    }

    pub async fn get_panel_with_cancel(
        &self,
        publisher_url: &str,
        cancel: Option<&CancellationToken>,
    ) -> Value {
        let endpoint = build_endpoint(publisher_url, "/panel.json");
        let safe_endpoint = self.redact(&endpoint);
        match self.send_with_cancel(Method::GET, &endpoint, cancel).await {
            Ok((status, body)) if (200..300).contains(&status) => {
                parse_panel(&body, &safe_endpoint)
            }
            Ok((status, _)) => json!({
                "ok": false,
                "endpoint": safe_endpoint,
                "httpStatus": status,
                "error": format!("发布器返回 HTTP {status}，请检查服务状态。"),
            }),
            Err(err) => json!({
                "ok": false,
                "endpoint": safe_endpoint,
                "error": err,
            }),
        }
    }

    pub async fn refresh_source(&self, publisher_url: &str, source_id: &str) -> Result<Value> {
        self.refresh_source_with_cancel(publisher_url, source_id, None)
            .await
    }

    pub async fn refresh_source_with_cancel(
        &self,
        publisher_url: &str,
        source_id: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value> {
        validate_source_id(source_id)?;
        let path = format!("/api/v1/sources/{}/refresh", encode_path_segment(source_id));
        Ok(self
            .send_control_with_cancel(Method::POST, publisher_url, &path, "refresh", source_id, cancel)
            .await)
    }

    pub async fn set_source_enabled(
        &self,
        publisher_url: &str,
        source_id: &str,
        enabled: bool,
    ) -> Result<Value> {
        self.set_source_enabled_with_cancel(publisher_url, source_id, enabled, None)
            .await
    }

    pub async fn set_source_enabled_with_cancel(
        &self,
        publisher_url: &str,
        source_id: &str,
        enabled: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value> {
        validate_source_id(source_id)?;
        let action = if enabled { "enable" } else { "disable" };
        let path = format!(
            "/api/v1/sources/{}/{action}",
            encode_path_segment(source_id)
        );
        Ok(self
            .send_control_with_cancel(Method::POST, publisher_url, &path, action, source_id, cancel)
            .await)
    }

    pub async fn delete_source(&self, publisher_url: &str, source_id: &str) -> Result<Value> {
        self.delete_source_with_cancel(publisher_url, source_id, None)
            .await
    }

    pub async fn delete_source_with_cancel(
        &self,
        publisher_url: &str,
        source_id: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value> {
        validate_source_id(source_id)?;
        let path = format!("/api/v1/sources/{}", encode_path_segment(source_id));
        Ok(self
            .send_control_with_cancel(Method::DELETE, publisher_url, &path, "delete", source_id, cancel)
            .await)
    }

    pub async fn get_source_log(
        &self,
        publisher_url: &str,
        source_id: &str,
        lines: u64,
    ) -> Result<Value> {
        self.get_source_log_with_cancel(publisher_url, source_id, lines, None)
            .await
    }

    pub async fn get_source_log_with_cancel(
        &self,
        publisher_url: &str,
        source_id: &str,
        lines: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value> {
        validate_source_id(source_id)?;
        let clamped = lines.clamp(1, MAX_LOG_LINES);
        let endpoint = build_endpoint(
            publisher_url,
            &format!(
                "/api/v1/sources/{}/log?lines={clamped}",
                encode_path_segment(source_id)
            ),
        );
        let safe_endpoint = self.redact(&endpoint);
        match self.send_with_cancel(Method::GET, &endpoint, cancel).await {
            Ok((404, _)) => Ok(json!({
                "ok": false,
                "sourceId": source_id,
                "httpStatus": 404,
                "lines": [],
                "truncated": false,
                "error": format!("路由器端点 404：该来源没有日志能力（{safe_endpoint}）"),
            })),
            Ok((status, _)) if !(200..300).contains(&status) => Ok(json!({
                "ok": false,
                "sourceId": source_id,
                "httpStatus": status,
                "lines": [],
                "truncated": false,
                "error": format!("日志请求失败（HTTP {status}）。"),
            })),
            Ok((status, body)) => {
                let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&body) else {
                    return Ok(json!({
                        "ok": false,
                        "sourceId": source_id,
                        "httpStatus": status,
                        "lines": [],
                        "truncated": false,
                        "error": format!("日志响应不是 JSON（HTTP {status}）。"),
                    }));
                };
                if root.get("ok").and_then(Value::as_bool) == Some(false) {
                    let error = root
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| self.redact(s))
                        .unwrap_or_else(|| "发布器报告 ok=false。".to_string());
                    return Ok(json!({
                        "ok": false,
                        "sourceId": source_id,
                        "httpStatus": status,
                        "lines": [],
                        "truncated": false,
                        "error": error,
                    }));
                }
                let lines_out: Vec<Value> = root
                    .get("lines")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| match item {
                                Value::String(s) if !s.trim().is_empty() => {
                                    Some(Value::String(self.redact(s)))
                                }
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(json!({
                    "ok": true,
                    "sourceId": source_id,
                    "httpStatus": status,
                    "log_path": root.get("log_path").and_then(Value::as_str).unwrap_or(""),
                    "lines": lines_out,
                    "truncated": root.get("truncated").and_then(Value::as_bool).unwrap_or(false),
                    "error": "",
                }))
            }
            Err(err) => Ok(json!({
                "ok": false,
                "sourceId": source_id,
                "httpStatus": 0,
                "lines": [],
                "truncated": false,
                "error": err,
            })),
        }
    }

    async fn send_control_with_cancel(
        &self,
        method: Method,
        publisher_url: &str,
        path: &str,
        action: &str,
        source_id: &str,
        cancel: Option<&CancellationToken>,
    ) -> Value {
        let endpoint = build_endpoint(publisher_url, path);
        let safe_endpoint = self.redact(&endpoint);
        let started = std::time::Instant::now();
        match self.send_with_cancel(method, &endpoint, cancel).await {
            Ok((status, body)) if matches!(status, 404 | 405) => json!({
                "ok": false,
                "action": action,
                "sourceId": source_id,
                "status": "unsupported",
                "httpStatus": status,
                "duration_ms": started.elapsed().as_millis() as u64,
                "message": format!("路由器端点 {status}：这是旧发布器，不支持 {action}（{safe_endpoint}）"),
                "raw": truncate_chars(&self.redact(&body), MAX_BODY_CHARS),
            }),
            Ok((status, body)) => {
                let elapsed = started.elapsed().as_millis() as u64;
                let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&body) else {
                    return json!({
                        "ok": false,
                        "action": action,
                        "sourceId": source_id,
                        "status": "failed",
                        "httpStatus": status,
                        "duration_ms": elapsed,
                        "message": format!("响应不是 JSON（HTTP {status}）。"),
                        "raw": truncate_chars(&self.redact(&body), MAX_BODY_CHARS),
                    });
                };
                let http_ok = (200..300).contains(&status);
                let json_ok = root.get("ok").and_then(Value::as_bool).unwrap_or(true);
                let ok = http_ok && json_ok;
                let err_text = root
                    .get("error")
                    .and_then(Value::as_str)
                    .map(|s| self.redact(s))
                    .unwrap_or_default();
                let message = if ok {
                    format!("{action} 完成")
                } else if !err_text.is_empty() {
                    err_text
                } else if http_ok {
                    format!("发布器返回 ok=false（HTTP {status}）。")
                } else {
                    format!("控制请求失败（HTTP {status}）。")
                };
                let stdout_tail = root
                    .get("stdout_tail")
                    .and_then(Value::as_str)
                    .map(|s| self.redact(s))
                    .unwrap_or_default();
                json!({
                    "ok": ok,
                    "action": action,
                    "sourceId": source_id,
                    "status": if ok { "ok" } else { "failed" },
                    "httpStatus": status,
                    "message": message,
                    "duration_ms": root.get("duration_ms").and_then(Value::as_u64).unwrap_or(elapsed),
                    "exit_code": root.get("exit_code").cloned().unwrap_or(Value::Null),
                    "snapshot_updated": root.get("snapshot_updated").cloned().unwrap_or(Value::Null),
                    "stdout_tail": stdout_tail,
                    "raw": truncate_chars(&self.redact(&body), MAX_BODY_CHARS),
                })
            }
            Err(err) => json!({
                "ok": false,
                "action": action,
                "sourceId": source_id,
                "status": if cancel.is_some_and(CancellationToken::is_cancelled) { "cancelled" } else { "unreachable" },
                "httpStatus": 0,
                "duration_ms": started.elapsed().as_millis() as u64,
                "message": format!("路由器不可达：{err}"),
                "endpoint": safe_endpoint,
            }),
        }
    }

    async fn send_with_cancel(
        &self,
        method: Method,
        endpoint: &str,
        cancel: Option<&CancellationToken>,
    ) -> std::result::Result<(u16, String), String> {
        let mut req = self.http.request(method, endpoint);
        if let Some(tok) = self.router_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let op = async {
            let resp = tokio::time::timeout(self.timeout, req.send())
                .await
                .map_err(|_| "发布器响应超时，请检查连接后重试。".to_string())?
                .map_err(|e| self.redact(&format!("无法连接发布器：{e}")))?;
            let status = resp.status().as_u16();
            let body = tokio::time::timeout(self.timeout, resp.text())
                .await
                .map_err(|_| "发布器响应超时，请检查连接后重试。".to_string())?
                .map_err(|e| self.redact(&format!("读取发布器响应失败：{e}")))?;
            Ok((status, body))
        };

        match cancel {
            Some(token) => tokio::select! {
                _ = token.cancelled() => Err("请求已取消。".to_string()),
                res = op => res,
            },
            None => op.await,
        }
    }

    fn redact(&self, text: &str) -> String {
        match self.router_token.as_deref().filter(|s| !s.is_empty()) {
            Some(tok) => redact_sensitive(text, &[tok]),
            None => redact_sensitive(text, &[]),
        }
    }
}

pub fn validate_source_id(source_id: &str) -> Result<()> {
    let trimmed = source_id.trim();
    if trimmed.is_empty() {
        bail!("sourceId is required.");
    }
    if trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.chars().any(char::is_whitespace)
    {
        bail!("Invalid sourceId '{source_id}'.");
    }
    Ok(())
}

pub fn build_endpoint(publisher_url: &str, path: &str) -> String {
    let root = publisher_url.trim().trim_end_matches('/');
    if root.is_empty() {
        path.to_string()
    } else {
        format!("{root}/{}", path.trim_start_matches('/'))
    }
}

pub fn parse_health(body: &str, endpoint: &str) -> Value {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(body) else {
        return json!({
            "ok": false,
            "endpoint": endpoint,
            "error": "发布器 /health 返回的不是 JSON 对象。",
        });
    };
    if root.get("ok").and_then(Value::as_bool) == Some(false) {
        return json!({
            "ok": false,
            "endpoint": endpoint,
            "error": "发布器 /health 报告 ok=false。",
        });
    }
    let mut out = root;
    out.entry("ok".to_string()).or_insert(Value::Bool(true));
    out.insert("endpoint".to_string(), Value::String(endpoint.to_string()));
    Value::Object(out)
}

pub fn parse_sources(body: &str, endpoint: &str) -> Value {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(body) else {
        return json!({
            "ok": false,
            "endpoint": endpoint,
            "sources": [],
            "error": "发布器返回的不是 JSON 对象。",
        });
    };
    if root.get("ok").and_then(Value::as_bool) == Some(false) {
        let err = root
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("发布器报告 ok=false。");
        return json!({
            "ok": false,
            "endpoint": endpoint,
            "sources": [],
            "error": err,
        });
    }

    let mut sources: Vec<Value> = root
        .get("sources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|item| {
            item.get("source_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        })
        .collect();
    sources.sort_by(|a, b| {
        let la = a.get("source_id").and_then(Value::as_str).unwrap_or("");
        let lb = b.get("source_id").and_then(Value::as_str).unwrap_or("");
        la.cmp(lb)
    });

    let mut out = Map::new();
    out.insert("ok".to_string(), Value::Bool(true));
    out.insert("endpoint".to_string(), Value::String(endpoint.to_string()));
    out.insert(
        "schema".to_string(),
        root.get("schema")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    out.insert(
        "schema_version".to_string(),
        root.get("schema_version")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    out.insert(
        "count".to_string(),
        root.get("count")
            .cloned()
            .unwrap_or_else(|| json!(sources.len())),
    );
    out.insert(
        "expired_count".to_string(),
        root.get("expired_count").cloned().unwrap_or_else(|| {
            json!(
                sources
                    .iter()
                    .filter(|s| s.get("expired").and_then(Value::as_bool).unwrap_or(false))
                    .count()
            )
        }),
    );
    out.insert(
        "unhealthy_count".to_string(),
        root.get("unhealthy_count").cloned().unwrap_or_else(|| {
            json!(
                sources
                    .iter()
                    .filter(|s| {
                        s.get("effective_status").and_then(Value::as_str) != Some("ok")
                            || s.get("expired").and_then(Value::as_bool).unwrap_or(false)
                    })
                    .count()
            )
        }),
    );
    let control_plane_available = sources.iter().any(|s| s.get("capabilities").is_some());
    let disabled_count = sources
        .iter()
        .filter(|s| s.get("enabled").and_then(Value::as_bool) == Some(false))
        .count();
    let refreshable_count = sources
        .iter()
        .filter(|s| source_has_capability(s, "refresh"))
        .count();

    out.insert("controlPlaneAvailable".to_string(), json!(control_plane_available));
    out.insert("disabledCount".to_string(), json!(disabled_count));
    out.insert("refreshableCount".to_string(), json!(refreshable_count));
    out.insert("sources".to_string(), Value::Array(sources));
    Value::Object(out)
}

fn source_has_capability(source: &Value, cap: &str) -> bool {
    match source.get("capabilities") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .any(|name| name.eq_ignore_ascii_case(cap)),
        Some(Value::Object(map)) => map
            .iter()
            .any(|(name, val)| name.eq_ignore_ascii_case(cap) && val.as_bool() == Some(true)),
        _ => false,
    }
}

pub fn classify_panel_status(text: &str) -> &'static str {
    let token = text.trim().to_ascii_lowercase();
    if token.is_empty() {
        return "degraded";
    }
    if token.contains("error") || token.contains("fail") || token.contains("auth") {
        return "error";
    }
    if let Ok(numeric) = token.trim_end_matches('%').parse::<f64>()
        && numeric.is_finite()
    {
        return if numeric <= 5.0 {
            "error"
        } else if numeric <= 20.0 {
            "degraded"
        } else {
            "ready"
        };
    }
    match token.as_str() {
        "ok" | "up" | "true" | "on" | "ready" | "normal" | "good" | "connected" => "ready",
        _ => "degraded",
    }
}

pub fn parse_panel(body: &str, endpoint: &str) -> Value {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(body) else {
        return json!({
            "ok": false,
            "endpoint": endpoint,
            "error": "面板数据不是 JSON 对象。",
        });
    };

    let mut status_fields = Vec::new();
    flatten_object(
        root.get("status").and_then(Value::as_object),
        "status",
        1,
        true,
        &mut status_fields,
    );
    let status_severity = if status_fields.is_empty() {
        "degraded"
    } else {
        status_fields
            .iter()
            .filter_map(|f| f.get("severity").and_then(Value::as_str))
            .fold("ready", |acc, s| match (acc, s) {
                ("error", _) | (_, "error") => "error",
                ("degraded", _) | (_, "degraded") => "degraded",
                _ => "ready",
            })
    };
    let mut weather_fields = Vec::new();
    flatten_object(
        root.get("weather").and_then(Value::as_object),
        "weather",
        1,
        false,
        &mut weather_fields,
    );
    let plan_obj = root.get("plan").and_then(Value::as_object);
    let mut plan_fields = Vec::new();
    flatten_object(plan_obj, "plan", 1, false, &mut plan_fields);
    let todos_text = describe_todos(
        plan_obj
            .and_then(|p| p.get("todos"))
            .and_then(Value::as_array),
    );

    let known = [
        "schema",
        "schema_version",
        "updated",
        "status",
        "weather",
        "plan",
        "quota",
    ];
    let other_field_count = root
        .keys()
        .filter(|k| {
            !known
                .iter()
                .any(|known_key| k.eq_ignore_ascii_case(known_key))
        })
        .count();

    json!({
        "ok": true,
        "endpoint": endpoint,
        "schema": scalar_string(root.get("schema")),
        "schema_version": root.get("schema_version").cloned().unwrap_or_else(|| json!(0)),
        "updated": scalar_string(root.get("updated")),
        "statusSeverity": status_severity,
        "statusFields": status_fields,
        "weatherFields": weather_fields,
        "planFields": plan_fields,
        "todosText": todos_text,
        "otherFieldCount": other_field_count,
    })
}

fn flatten_object(
    obj: Option<&Map<String, Value>>,
    prefix: &str,
    depth: usize,
    classify: bool,
    out: &mut Vec<Value>,
) {
    let Some(map) = obj else {
        return;
    };
    for (key, value) in map {
        let label = if depth <= 1 || prefix.eq_ignore_ascii_case(key) {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            Value::Object(nested) if depth < 3 => {
                flatten_object(Some(nested), &label, depth + 1, classify, out);
            }
            Value::Object(_) => {}
            Value::Array(arr) => {
                let joined = arr
                    .iter()
                    .filter_map(|v| {
                        let s = scalar_string(Some(v));
                        (!s.is_empty()).then_some(s)
                    })
                    .collect::<Vec<_>>()
                    .join(" / ");
                if !joined.is_empty() {
                    if classify {
                        out.push(json!({ "label": label, "value": joined, "severity": "ready" }));
                    } else {
                        out.push(json!({ "label": label, "value": joined }));
                    }
                }
            }
            other => {
                let text = scalar_string(Some(other));
                if !text.is_empty() {
                    if classify {
                        let sev = classify_panel_status(&text);
                        out.push(json!({ "label": label, "value": text, "severity": sev }));
                    } else {
                        out.push(json!({ "label": label, "value": text }));
                    }
                }
            }
        }
    }
}

fn describe_todos(todos: Option<&Vec<Value>>) -> String {
    let Some(list) = todos.filter(|l| !l.is_empty()) else {
        return String::new();
    };
    let mut items = Vec::new();
    for item in list {
        match item {
            Value::Object(map) => {
                let text = scalar_string(map.get("text"));
                let meta = scalar_string(map.get("meta"));
                if !text.is_empty() {
                    if meta.is_empty() {
                        items.push(text);
                    } else {
                        items.push(format!("{text}({meta})"));
                    }
                }
            }
            other => {
                let text = scalar_string(Some(other));
                if !text.is_empty() {
                    items.push(text);
                }
            }
        }
    }
    if items.is_empty() {
        String::new()
    } else {
        format!("todos {} 项：{}", items.len(), items.join("；"))
    }
}

fn scalar_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| {
                let s = scalar_string(Some(v));
                (!s.is_empty()).then_some(s)
            })
            .collect::<Vec<_>>()
            .join(" / "),
        Some(Value::Object(_)) => String::new(),
    }
}

fn encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}
