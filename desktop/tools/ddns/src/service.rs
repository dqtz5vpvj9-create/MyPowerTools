use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::config::{
    DdnsConfig, DdnsState, LoadedConfig, MAX_WATCH_BACKOFF, PROVIDER_TENCENT_DNSPOD,
    SCHEMA_VERSION, append_log, compute_backoff, empty_status, encode_form_body, format_timestamps,
    load_config, redact_sensitive, unconfigured_status, write_atomic,
};
use crate::net::{AdapterProvider, SystemAdapterProvider, parse_strict_ipv4, select_adapter_ipv4};

pub const UNIT_ID: &str = "ddns.service";
pub const PUBLIC_IP_TIMEOUT: Duration = Duration::from_secs(15);
pub const DNSPOD_TIMEOUT: Duration = Duration::from_secs(20);
pub const DEFAULT_DNSPOD_BASE_URL: &str = "https://dnsapi.cn";
pub const DEFAULT_IP_ENDPOINTS: [&str; 2] = ["https://api.ipify.org", "https://ifconfig.me/ip"];
const MAX_DELAY_SLICE: Duration = Duration::from_millis((u32::MAX - 1) as u64);
const MAX_ERROR_MESSAGE_CHARS: usize = 2000;

#[derive(Clone, Debug)]
pub struct WatchOptions {
    pub min_backoff: Option<Duration>,
    pub max_backoff: Duration,
    pub heartbeat_path: Option<PathBuf>,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            min_backoff: None,
            max_backoff: MAX_WATCH_BACKOFF,
            heartbeat_path: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DdnsEndpoints {
    pub dnspod_base_url: String,
    pub ip_endpoints: Vec<String>,
    pub public_ip_timeout: Duration,
    pub dnspod_timeout: Duration,
}

impl DdnsEndpoints {
    pub fn production() -> Self {
        Self {
            dnspod_base_url: DEFAULT_DNSPOD_BASE_URL.to_string(),
            ip_endpoints: DEFAULT_IP_ENDPOINTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            public_ip_timeout: PUBLIC_IP_TIMEOUT,
            dnspod_timeout: DNSPOD_TIMEOUT,
        }
    }
}

pub struct DdnsRuntime {
    pub client: Client,
    pub endpoints: DdnsEndpoints,
    pub adapters: Arc<dyn AdapterProvider>,
}

impl DdnsRuntime {
    pub fn production() -> Result<Self> {
        let client = Client::builder()
            .use_rustls_tls()
            .build()
            .context("Failed to initialize HTTP client with rustls")?;
        Ok(Self {
            client,
            endpoints: DdnsEndpoints::production(),
            adapters: Arc::new(SystemAdapterProvider),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct UpdateOptions {
    pub override_ip: Option<String>,
    pub force: bool,
    pub dry_run: bool,
}

pub async fn get_wan_ip(
    config: &DdnsConfig,
    options: &UpdateOptions,
    runtime: &DdnsRuntime,
    cancel: Option<&CancellationToken>,
) -> Result<String> {
    if let Some(override_ip) = options
        .override_ip
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(override_ip.to_string());
    }

    let source = config.normalized_ip_source();
    if matches!(source.as_str(), "internet" | "wan") {
        for endpoint in &runtime.endpoints.ip_endpoints {
            if let Ok(body) = http_get_with_deadline(
                &runtime.client,
                endpoint,
                runtime.endpoints.public_ip_timeout,
                cancel,
            )
            .await
            {
                let candidate = body.trim();
                if parse_strict_ipv4(candidate).is_ok() {
                    return Ok(candidate.to_string());
                }
            }
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                bail!("DDNS operation cancelled.");
            }
        }
        bail!("Unable to determine public IP from external sources.");
    }

    let adapters = runtime.adapters.list_adapters()?;
    select_adapter_ipv4(&adapters, &config.adapter_description)
}

async fn http_get_with_deadline(
    client: &Client,
    url: &str,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<String> {
    let request = async {
        let resp = client
            .get(url)
            .send()
            .await
            .map_err(|err| anyhow::anyhow!("GET {} failed: {}", redact_sensitive(url), redact_sensitive(&err.to_string())))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("GET {} returned HTTP {status}", redact_sensitive(url));
        }
        resp.text()
            .await
            .map_err(|err| anyhow::anyhow!("Failed to read response body from {}: {}", redact_sensitive(url), redact_sensitive(&err.to_string())))
    };

    match cancel {
        Some(token) => tokio::select! {
            _ = token.cancelled() => bail!("DDNS operation cancelled."),
            result = tokio::time::timeout(timeout, request) => {
                result.map_err(|_| anyhow::anyhow!("GET {url} timed out after {timeout:?}"))?
            }
        },
        None => tokio::time::timeout(timeout, request)
            .await
            .map_err(|_| anyhow::anyhow!("GET {url} timed out after {timeout:?}"))?,
    }
}

pub async fn invoke_dnspod_api(
    action: &str,
    params: &[(&str, &str)],
    config: &DdnsConfig,
    runtime: &DdnsRuntime,
    cancel: Option<&CancellationToken>,
) -> Result<Value> {
    let login_token = config.login_token();
    let mut fields = Vec::with_capacity(params.len() + 2);
    fields.push(("login_token", login_token.as_str()));
    fields.push(("format", "json"));
    fields.extend_from_slice(params);

    let encoded = encode_form_body(&fields);
    let url = format!(
        "{}/{}",
        runtime.endpoints.dnspod_base_url.trim_end_matches('/'),
        action.trim_start_matches('/')
    );

    let request = async {
        let resp = runtime
            .client
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(encoded)
            .send()
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "DNSPod {action} network error: {}",
                    config.redact(&err.to_string())
                )
            })?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "DNSPod {action} HTTP {status}: {}",
                truncate_chars(&config.redact(&body), MAX_ERROR_MESSAGE_CHARS)
            );
        }
        let body = resp.text().await.map_err(|err| {
            anyhow::anyhow!(
                "DNSPod {action} read error: {}",
                config.redact(&err.to_string())
            )
        })?;
        let parsed: Value = serde_json::from_str(&body).map_err(|err| {
            anyhow::anyhow!(
                "DNSPod {action} invalid JSON: {}",
                truncate_chars(&config.redact(&err.to_string()), MAX_ERROR_MESSAGE_CHARS)
            )
        })?;
        Ok(parsed)
    };

    let response = match cancel {
        Some(token) => tokio::select! {
            _ = token.cancelled() => bail!("DDNS operation cancelled."),
            result = tokio::time::timeout(runtime.endpoints.dnspod_timeout, request) => {
                result.map_err(|_| anyhow::anyhow!("DNSPod {action} timed out after {:?}", runtime.endpoints.dnspod_timeout))??
            }
        },
        None => tokio::time::timeout(runtime.endpoints.dnspod_timeout, request)
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "DNSPod {action} timed out after {:?}",
                    runtime.endpoints.dnspod_timeout
                )
            })??,
    };

    let code = json_string_scalar(response.pointer("/status/code"));
    if action == "Record.List" && code == "10" {
        return Ok(json!({ "records": [] }));
    }
    if code != "1" {
        let message = json_string_scalar(response.pointer("/status/message"));
        bail!(
            "DNSPod {action} failed: {} (code {code})",
            truncate_chars(&config.redact(&message), MAX_ERROR_MESSAGE_CHARS)
        );
    }

    Ok(response)
}

pub async fn list_records(
    config: &DdnsConfig,
    runtime: &DdnsRuntime,
    cancel: Option<&CancellationToken>,
) -> Result<Value> {
    let domain = config.main_domain.trim();
    let sub_domain = config.sub_domain.trim();
    let response = invoke_dnspod_api(
        "Record.List",
        &[
            ("domain", domain),
            ("sub_domain", sub_domain),
            ("record_type", "A"),
        ],
        config,
        runtime,
        cancel,
    )
    .await?;
    Ok(response
        .get("records")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new())))
}

pub async fn invoke_update(
    config: &DdnsConfig,
    data_root: &Path,
    options: &UpdateOptions,
    runtime: &DdnsRuntime,
    cancel: Option<&CancellationToken>,
) -> Result<DdnsState> {
    let state_path = data_root.join("ddns-state.json");
    let log_path = data_root.join("ddns.log");
    let domain = config.main_domain.trim();
    let sub_domain = config.sub_domain.trim();
    let record_name = config.record_name();

    let raw_wan_ip = get_wan_ip(config, options, runtime, cancel).await?;
    // Match ddns.ps1: reject invalid IPv4 addresses BEFORE calling DNSPod API.
    let wan_ip_parsed = parse_strict_ipv4(&raw_wan_ip)?;
    let wan_ip = wan_ip_parsed.to_string();

    let records_val = list_records(config, runtime, cancel).await?;
    let records = records_val.as_array().cloned().unwrap_or_default();

    // Preserve legacy selection rule: prefer a record already equal to WAN IP, else first record.
    let primary = records
        .iter()
        .find(|r| json_string_scalar(r.get("value")) == wan_ip)
        .or_else(|| records.first());

    let domain_ip = primary
        .map(|r| json_string_scalar(r.get("value")))
        .unwrap_or_default();
    let ttl_str = config.ttl_string();
    let (checked_at, checked_at_utc) = format_timestamps(SystemTime::now());

    let mut updated = false;
    let message;
    let record_id;

    match primary {
        None => {
            if options.dry_run {
                record_id = String::new();
                message = format!("dry-run: would create {record_name} -> {wan_ip}");
            } else {
                let result = invoke_dnspod_api(
                    "Record.Create",
                    &[
                        ("domain", domain),
                        ("sub_domain", sub_domain),
                        ("record_type", "A"),
                        ("record_line", "默认"),
                        ("value", wan_ip.as_str()),
                        ("ttl", ttl_str.as_str()),
                    ],
                    config,
                    runtime,
                    cancel,
                )
                .await?;
                record_id = json_string_scalar(result.pointer("/record/id"));
                updated = true;
                message = format!("created {record_name} -> {wan_ip}");
            }
        }
        Some(existing) => {
            record_id = json_string_scalar(existing.get("id"));
            if domain_ip == wan_ip && !options.force {
                message = format!("IP dont need UPDATE... ({record_name} already {wan_ip})");
            } else if options.dry_run {
                message = format!("dry-run: would update {record_name} -> {wan_ip}");
            } else {
                if record_id.is_empty() {
                    bail!("DNSPod Record.List returned an existing record without an id.");
                }
                invoke_dnspod_api(
                    "Record.Modify",
                    &[
                        ("domain", domain),
                        ("record_id", record_id.as_str()),
                        ("sub_domain", sub_domain),
                        ("record_type", "A"),
                        ("record_line", "默认"),
                        ("value", wan_ip.as_str()),
                        ("ttl", ttl_str.as_str()),
                    ],
                    config,
                    runtime,
                    cancel,
                )
                .await?;
                updated = true;
                message = format!("updated {record_name} -> {wan_ip}");
            }
        }
    }

    // Only delete duplicate same-name A records on an actual write (never during unchanged polls).
    if updated && config.clear_same_name_records && records.len() > 1 {
        let mut removed = 0usize;
        for extra in &records {
            let extra_id = json_string_scalar(extra.get("id"));
            if extra_id.is_empty() || extra_id == record_id {
                continue;
            }
            invoke_dnspod_api(
                "Record.Remove",
                &[("domain", domain), ("record_id", extra_id.as_str())],
                config,
                runtime,
                cancel,
            )
            .await?;
            removed += 1;
        }
        if removed > 0 {
            let _ = append_log(
                &log_path,
                &format!("{checked_at} removed {removed} duplicate A record(s) for {record_name}"),
            );
        }
    }

    let state = DdnsState {
        schema_version: SCHEMA_VERSION,
        provider: PROVIDER_TENCENT_DNSPOD.to_string(),
        checked_at: checked_at.clone(),
        checked_at_utc,
        wan_ip: wan_ip.clone(),
        domain_ip: domain_ip.clone(),
        record: record_name,
        record_id,
        updated,
        message: message.clone(),
    };

    if !options.dry_run {
        let bytes =
            serde_json::to_vec_pretty(&state).context("Failed to serialize ddns-state.json")?;
        write_atomic(&state_path, &bytes)?;
        let _ = append_log(&log_path, &format!("{checked_at} WAN-IP: {wan_ip}"));
        let _ = append_log(&log_path, &format!("{checked_at} DOMAIN-IP: {domain_ip}"));
        let _ = append_log(&log_path, &format!("{checked_at} {message}"));
    }

    Ok(state)
}

pub async fn execute_with(
    root: &Path,
    command: &str,
    args: Value,
    runtime: &DdnsRuntime,
) -> Result<Value> {
    execute_with_cancel(root, command, args, runtime, None).await
}

pub async fn execute_with_cancel(
    root: &Path,
    command: &str,
    args: Value,
    runtime: &DdnsRuntime,
    cancel: Option<&CancellationToken>,
) -> Result<Value> {
    let config_path = args.get("configPath").and_then(Value::as_str);
    let normalized = command.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "status" | "ddns.status" => match load_config(root, config_path) {
            Ok(loaded) => read_status(&loaded.data_root, &loaded.config),
            Err(err) => Ok(unconfigured_status(&redact_sensitive(&err.to_string()))),
        },
        "config" | "ddns.config" => {
            let loaded = load_config(root, config_path)
                .map_err(|err| anyhow::anyhow!("{}", redact_sensitive(&err.to_string())))?;
            Ok(loaded.config.to_safe_json(&loaded.path, &loaded.data_root))
        }
        "list" | "ddns.list" => {
            let loaded = load_config(root, config_path)
                .map_err(|err| anyhow::anyhow!("{}", redact_sensitive(&err.to_string())))?;
            list_records(&loaded.config, runtime, cancel).await
        }
        "update" | "ddns.update" => {
            let loaded = load_config(root, config_path)
                .map_err(|err| anyhow::anyhow!("{}", redact_sensitive(&err.to_string())))?;
            if !loaded.config.enabled {
                return Ok(json!({
                    "schemaVersion": SCHEMA_VERSION,
                    "provider": PROVIDER_TENCENT_DNSPOD,
                    "enabled": false,
                    "updated": false,
                    "skipped": true,
                    "record": loaded.config.record_name(),
                    "message": "DDNS is disabled in configuration.",
                }));
            }
            let options = UpdateOptions {
                override_ip: args
                    .get("overrideIp")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                force: args.get("force").and_then(Value::as_bool).unwrap_or(false),
                dry_run: args.get("dryRun").and_then(Value::as_bool).unwrap_or(false),
            };
            let state =
                invoke_update(&loaded.config, &loaded.data_root, &options, runtime, cancel).await?;
            serde_json::to_value(state).context("Failed to convert DDNS state to JSON")
        }
        "watch" | "ddns.watch" => {
            bail!(
                "Command '{command}' is a long-running service; use run(root, \"{UNIT_ID}\", cancel) instead."
            )
        }
        other => bail!(
            "Unknown DDNS command '{other}'. Supported commands: status, config, update, list."
        ),
    }
}

pub async fn run_with(
    root: PathBuf,
    unit: String,
    cancel: CancellationToken,
    runtime: &DdnsRuntime,
) -> Result<()> {
    run_with_options(root, unit, cancel, runtime, WatchOptions::default()).await
}

pub async fn run_with_options(
    root: PathBuf,
    unit: String,
    cancel: CancellationToken,
    runtime: &DdnsRuntime,
    options: WatchOptions,
) -> Result<()> {
    if unit != UNIT_ID {
        bail!("Unknown DDNS service unit '{unit}'; expected '{UNIT_ID}'.");
    }

    let heartbeat_path = options
        .heartbeat_path
        .unwrap_or_else(|| root.join("state").join(format!("{UNIT_ID}.heartbeat")));
    let mut consecutive_failures = 0u32;

    loop {
        if cancel.is_cancelled() {
            break;
        }

        let loaded_result: Result<LoadedConfig> = load_config(&root, None);
        let mut base_interval = Duration::from_secs(60);
        let status: &str;
        let mut safe_error = String::new();

        match loaded_result {
            Err(err) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                status = "config-missing";
                let data_root = crate::config::default_data_root(&root);
                let (ts, _) = format_timestamps(SystemTime::now());
                let safe = redact_sensitive(&err.to_string());
                let msg = format!("CONFIG-MISSING: {safe}");
                safe_error = truncate_chars(&msg, MAX_ERROR_MESSAGE_CHARS).to_string();
                let line = format!("{ts} ERROR: {msg}");
                if let Err(log_err) = append_log(&data_root.join("ddns.log"), &line) {
                    eprintln!("DDNS: {msg}. Log unavailable: {log_err}");
                }
            }
            Ok(loaded) => {
                base_interval = loaded.config.interval_duration();
                if !loaded.config.enabled {
                    consecutive_failures = 0;
                    status = "disabled";
                    let (ts, _) = format_timestamps(SystemTime::now());
                    let _ = append_log(
                        &loaded.data_root.join("ddns.log"),
                        &format!("{ts} DISABLED: skipping DDNS update"),
                    );
                } else {
                    match invoke_update(
                        &loaded.config,
                        &loaded.data_root,
                        &UpdateOptions::default(),
                        runtime,
                        Some(&cancel),
                    )
                    .await
                    {
                        Ok(_) => {
                            consecutive_failures = 0;
                            status = "ok";
                        }
                        Err(err) => {
                            if cancel.is_cancelled() {
                                break;
                            }
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            status = "error";
                            let (ts, _) = format_timestamps(SystemTime::now());
                            let safe = loaded.config.redact(&err.to_string());
                            safe_error = truncate_chars(&safe, MAX_ERROR_MESSAGE_CHARS).to_string();
                            let line = format!("{ts} ERROR: {safe}");
                            if let Err(log_err) = append_log(&loaded.data_root.join("ddns.log"), &line)
                            {
                                eprintln!("DDNS: {safe}. Log unavailable: {log_err}");
                            }
                        }
                    }
                }
            }
        }

        let wait_base = options.min_backoff.unwrap_or(base_interval);
        let delay = if consecutive_failures > 0 {
            compute_backoff(wait_base, consecutive_failures, options.max_backoff)
        } else {
            base_interval
        };

        let (_, observed_utc) = format_timestamps(SystemTime::now());
        let hb_line = format!(
            "{observed_utc} {UNIT_ID} status={status} failures={consecutive_failures} retry_ms={} pid={}{}\n",
            delay.as_millis(),
            std::process::id(),
            if safe_error.is_empty() {
                String::new()
            } else {
                format!(" error={}", safe_error.replace('\n', " "))
            }
        );
        if let Err(hb_err) = write_atomic(&heartbeat_path, hb_line.as_bytes()) {
            eprintln!("DDNS heartbeat write failed ({}): {hb_err}", heartbeat_path.display());
        }

        if sleep_interruptible(delay, &cancel).await {
            break;
        }
    }

    Ok(())
}

async fn sleep_interruptible(total: Duration, cancel: &CancellationToken) -> bool {
    let mut remaining = total;
    while !remaining.is_zero() {
        let slice = remaining.min(MAX_DELAY_SLICE);
        tokio::select! {
            _ = cancel.cancelled() => return true,
            _ = tokio::time::sleep(slice) => {
                remaining = remaining.saturating_sub(slice);
            }
        }
    }
    cancel.is_cancelled()
}

fn read_status(data_root: &Path, config: &DdnsConfig) -> Result<Value> {
    let state_path = data_root.join("ddns-state.json");
    if !state_path.is_file() {
        return Ok(empty_status());
    }
    let raw = std::fs::read_to_string(&state_path).map_err(|err| {
        anyhow::anyhow!(
            "Failed to read {}: {}",
            state_path.display(),
            config.redact(&err.to_string())
        )
    })?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let mut parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
        anyhow::anyhow!(
            "Failed to parse {}: {}",
            state_path.display(),
            config.redact(&err.to_string())
        )
    })?;
    if let Some(msg) = parsed
        .get("message")
        .and_then(Value::as_str)
        .map(|s| config.redact(s))
    {
        parsed["message"] = Value::String(msg);
    }
    Ok(parsed)
}

fn json_string_scalar(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}
