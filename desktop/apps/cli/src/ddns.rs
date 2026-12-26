//! `mpt ddns status|update|list|watch` (local state/config validation + HostControl `ddns.*`).
//!
//! Never spawns `pwsh` / `ddns.ps1` and never prints `secretId` or `secretToken`.

use crate::args::{get_option, has_flag, write_line_tolerant};
use crate::commands::resolve_stream_event_state;
use crate::ipc_clients::{HostControlClient, new_invocation_id};
use crate::paths::{make_absolute_lossy, parse_optional_data_root, resolve_data_root};
use crate::redact::redact;
use crate::tool::host_endpoint_option;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// Validated subset of `ddns-config.json` (credentials are held privately and never printed).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DdnsConfig {
    pub main_domain: String,
    pub sub_domain: String,
    pub secret_id: String,
    pub secret_token: String,
    #[serde(default)]
    pub ip_source: String,
    #[serde(default)]
    pub adapter_description: String,
    #[serde(default)]
    pub check_interval_minutes: Option<u32>,
    #[serde(default)]
    pub ttl_seconds: Option<u32>,
    #[serde(default)]
    pub clear_same_name_records: bool,
    #[serde(default)]
    pub data_root: String,
}

impl DdnsConfig {
    /// Validates required fields matching `tools/ddns/ddns.ps1`.
    pub fn validate(&self) -> Result<(), String> {
        if self.main_domain.trim().is_empty()
            || self.sub_domain.trim().is_empty()
            || self.secret_id.trim().is_empty()
            || self.secret_token.trim().is_empty()
        {
            return Err(
                "ddns-config.json is incomplete: mainDomain/subDomain/secretId/secretToken are required."
                    .to_owned(),
            );
        }
        if self.ip_source.eq_ignore_ascii_case("adapter")
            && self.adapter_description.trim().is_empty()
        {
            return Err(
                "ipSource 'adapter' requires adapterDescription in ddns-config.json.".to_owned(),
            );
        }
        Ok(())
    }

    /// Resolves the DDNS state/log data root.
    pub fn resolve_data_root(&self, fallback_root: &Path) -> PathBuf {
        if !self.data_root.trim().is_empty() {
            make_absolute_lossy(Path::new(self.data_root.trim()))
        } else {
            fallback_root.join("ddns")
        }
    }
}

/// Safe public summary of a DDNS config (omits credentials).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DdnsStatusFallback {
    pub schema_version: u32,
    pub provider: &'static str,
    pub configured: bool,
    pub checked_at: Option<String>,
    pub wan_ip: Option<String>,
    pub domain_ip: Option<String>,
    pub updated: bool,
    pub message: String,
}

/// Strict IPv4 validation matching `ddns-tests.ps1` (`^\d{1,3}(\.\d{1,3}){3}$` + valid octets).
pub fn validate_ipv4(raw: &str) -> Result<Ipv4Addr, String> {
    let trimmed = raw.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 4
        || !parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!("Invalid IPv4 address: {trimmed}"));
    }
    trimmed
        .parse::<Ipv4Addr>()
        .map_err(|_| format!("Invalid IPv4 address: {trimmed}"))
}

/// Reads and validates a DDNS config file from disk.
pub fn load_ddns_config(path: &Path) -> Result<DdnsConfig, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
    let cfg: DdnsConfig = serde_json::from_str(&text)
        .map_err(|err| format!("Invalid DDNS config {}: {}", path.display(), redact(&err.to_string())))?;
    cfg.validate()?;
    Ok(cfg)
}

/// Resolves the first existing `ddns-config.json` candidate.
pub fn resolve_ddns_config_path(
    explicit: Option<&str>,
    repo_root: &Path,
    data_root: &Path,
) -> Option<PathBuf> {
    if let Some(raw) = explicit.filter(|s| !s.trim().is_empty()) {
        return Some(make_absolute_lossy(Path::new(raw.trim())));
    }
    let candidates = [
        repo_root.join("modules").join("ddns").join("bin").join("ddns-config.json"),
        repo_root.join("service-units").join("ddns.service").join("bin").join("ddns-config.json"),
        repo_root.join("ddns").join("ddns-config.json"),
        repo_root.join("tools").join("ddns").join("ddns-config.json"),
        data_root.join("ddns").join("ddns-config.json"),
        data_root.join("state").join("tools").join("ddns").join("ddns-config.json"),
        data_root.join("tools").join("ddns").join("ddns-config.json"),
        data_root.join("ddns-config.json"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

/// Reads local `ddns-state.json` (or synthesizes the exact unconfigured/initial JSON payload).
pub fn read_local_ddns_status(
    explicit_config: Option<&str>,
    repo_root: &Path,
    data_root: &Path,
) -> Value {
    let Some(cfg_path) = resolve_ddns_config_path(explicit_config, repo_root, data_root) else {
        return serde_json::to_value(DdnsStatusFallback {
            schema_version: 1,
            provider: "tencent-dnspod",
            configured: false,
            checked_at: None,
            wan_ip: None,
            domain_ip: None,
            updated: false,
            message: "ddns-config.json was not found.".to_owned(),
        })
        .unwrap_or(Value::Null);
    };
    let cfg = match load_ddns_config(&cfg_path) {
        Ok(c) => c,
        Err(msg) => {
            return serde_json::to_value(DdnsStatusFallback {
                schema_version: 1,
                provider: "tencent-dnspod",
                configured: false,
                checked_at: None,
                wan_ip: None,
                domain_ip: None,
                updated: false,
                message: msg,
            })
            .unwrap_or(Value::Null);
        }
    };
    let state_path = cfg.resolve_data_root(data_root).join("ddns-state.json");
    if state_path.is_file() {
        if let Ok(text) = std::fs::read_to_string(&state_path) {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                return val;
            }
        }
    }
    json!({
        "schemaVersion": 1,
        "checkedAt": null,
        "wanIp": null,
        "domainIp": null,
        "updated": false,
        "message": "No update has run yet."
    })
}

fn extract_ddns_subcommand(args: &[String]) -> &str {
    let mut i = 0;
    while i < args.len() {
        let cur = args[i].as_str();
        if cur.starts_with("--") {
            if cur.contains('=')
                || cur.eq_ignore_ascii_case("--force")
                || cur.eq_ignore_ascii_case("--json")
                || cur.eq_ignore_ascii_case("--help")
            {
                i += 1;
            } else {
                i += 2;
            }
            continue;
        }
        if cur.eq_ignore_ascii_case("-ConfigPath") || cur.eq_ignore_ascii_case("-OverrideIp") {
            i += 2;
            continue;
        }
        if cur.eq_ignore_ascii_case("-Force") || cur == "-h" {
            i += 1;
            continue;
        }
        return cur;
    }
    "status"
}

/// Handles `mpt ddns status|update|list|watch [--config <path>] [--force] [--override-ip <ip>]`.
pub async fn run_ddns<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    repo_root: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let subcommand = extract_ddns_subcommand(args).to_ascii_lowercase();
    if !matches!(subcommand.as_str(), "status" | "update" | "list" | "watch") {
        write_line_tolerant(
            stderr,
            "Usage: mpt ddns <status|update|list|watch> [--config <path>] [--force] [--override-ip <ip>]",
        );
        return 2;
    }

    let config_opt = get_option(args, "--config").or_else(|| get_option(args, "-ConfigPath"));
    let override_ip = get_option(args, "--override-ip").or_else(|| get_option(args, "-OverrideIp"));
    let force = has_flag(args, "--force") || has_flag(args, "-Force");
    let endpoint = host_endpoint_option(args);
    let data_root_opt = get_option(args, "--data-root");

    if let Some(ip) = override_ip {
        if let Err(err) = validate_ipv4(ip) {
            write_line_tolerant(stderr, &err);
            return 2;
        }
    }

    let cmd_id = format!("ddns.{subcommand}");
    let payload = json!({
        "configPath": config_opt.map(|p| make_absolute_lossy(Path::new(p)).to_string_lossy().into_owned()),
        "force": force,
        "overrideIp": override_ip.map(str::trim),
    });

    let data_root_buf = parse_optional_data_root(data_root_opt);
    if subcommand == "watch" {
        let mut client = match HostControlClient::connect(endpoint, data_root_buf.as_deref()).await {
            Ok(c) => c,
            Err(err) => {
                write_line_tolerant(
                    stderr,
                    &format!(
                        "DDNS watch requires running HostControl ({cmd_id}): {}",
                        redact(&err.to_string())
                    ),
                );
                return 1;
            }
        };
        let invocation_id = new_invocation_id();
        let mut stream = match client
            .execute_command_stream(&invocation_id, &cmd_id, &payload)
            .await
        {
            Ok(s) => s,
            Err(status) if status.code() == tonic::Code::NotFound => {
                write_line_tolerant(
                    stderr,
                    &format!("Command '{cmd_id}' is not available on this mpt-core platform."),
                );
                return 3;
            }
            Err(status) => {
                write_line_tolerant(stderr, &format!("DDNS watch failed: {}", redact(status.message())));
                return 1;
            }
        };
        let mut cancel_client = client.clone();
        let mut saw_terminal = false;
        let mut final_state = String::new();
        loop {
            tokio::select! {
                biased;
                _ = tokio::signal::ctrl_c() => {
                    if let Err(err) = cancel_client.cancel_command(&invocation_id).await {
                        write_line_tolerant(stderr, &format!("Warning: could not confirm cancellation: {}", redact(err.message())));
                    }
                    return 130;
                }
                msg = stream.message() => match msg {
                    Ok(Some(evt)) => {
                        final_state = resolve_stream_event_state(&evt).to_owned();
                        if !evt.message.is_empty() {
                            write_line_tolerant(stdout, &redact(&evt.message));
                        }
                        if evt.terminal {
                            saw_terminal = true;
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(status) => {
                        write_line_tolerant(stderr, &format!("DDNS watch error: {}", redact(status.message())));
                        return 1;
                    }
                }
            }
        }
        if !saw_terminal {
            write_line_tolerant(
                stderr,
                "DDNS watch stream ended before a terminal result was received.",
            );
            return 1;
        }
        return if final_state == "succeeded" { 0 } else { 1 };
    }

    // Try live HostControl first when available.
    match HostControlClient::connect(endpoint, data_root_buf.as_deref()).await {
        Ok(mut client) => match client
            .execute_command(&new_invocation_id(), &cmd_id, &payload)
            .await
        {
            Ok(resp) => {
                if resp.state == "succeeded" {
                    if !resp.summary.is_empty() {
                        write_line_tolerant(stdout, &redact(&resp.summary));
                    }
                    return 0;
                }
                if subcommand != "status" {
                    let err_msg = if resp.error_message.is_empty() {
                        &resp.summary
                    } else {
                        &resp.error_message
                    };
                    write_line_tolerant(stderr, &redact(err_msg));
                    return 1;
                }
                write_line_tolerant(
                    stderr,
                    "Live DDNS status failed. Showing local ddns-state.json only.",
                );
            }
            Err(status) if subcommand != "status" => {
                if status.code() == tonic::Code::NotFound {
                    write_line_tolerant(
                        stderr,
                        &format!("Command '{cmd_id}' is not available on this mpt-core platform."),
                    );
                    return 3;
                }
                write_line_tolerant(
                    stderr,
                    &format!("DDNS command failed: {}", redact(status.message())),
                );
                return 1;
            }
            Err(status) => {
                if endpoint.is_some() {
                    write_line_tolerant(
                        stderr,
                        &format!("DDNS status failed: {}", redact(status.message())),
                    );
                    return 1;
                }
                write_line_tolerant(
                    stderr,
                    &format!(
                        "Runner unavailable ({}). Showing local DDNS status only.",
                        redact(status.message())
                    ),
                );
            }
        },
        Err(err) => {
            if subcommand == "status" && endpoint.is_some() {
                write_line_tolerant(
                    stderr,
                    &format!("DDNS status failed: {}", redact(&err.to_string())),
                );
                return 1;
            }
            if subcommand == "status" {
                write_line_tolerant(
                    stderr,
                    "Runner unavailable. Showing local DDNS status only.",
                );
            }
        }
    }

    if subcommand == "status" {
        let data_root = match resolve_data_root(data_root_opt) {
            Ok(d) => d,
            Err(err) => {
                write_line_tolerant(stderr, &err.to_string());
                return 1;
            }
        };
        let status = read_local_ddns_status(config_opt, repo_root, &data_root);
        write_line_tolerant(
            stdout,
            &serde_json::to_string_pretty(&status).unwrap_or_default(),
        );
        return 0;
    }

    write_line_tolerant(
        stderr,
        &format!(
            "DDNS command '{cmd_id}' requires the running Runner HostControl service (no pwsh/ddns.ps1 fallback)."
        ),
    );
    3
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn validates_ipv4_and_ddns_config_without_exposing_secrets() {
        assert_eq!(
            validate_ipv4(" 192.0.2.50 ").unwrap(),
            Ipv4Addr::new(192, 0, 2, 50)
        );
        for bad in ["999.1.2.3", "127.1", "::1", "error response", ""] {
            assert!(validate_ipv4(bad).is_err(), "expected invalid: {bad}");
        }

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mpt-cli-ddns-{}-{nanos}", std::process::id()));
        let data = root.join("data");
        let ddns_dir = data.join("ddns");
        std::fs::create_dir_all(&ddns_dir).unwrap();
        let cfg_path = ddns_dir.join("ddns-config.json");
        std::fs::write(
            &cfg_path,
            r#"{
              "mainDomain": "example.test",
              "subDomain": "home",
              "secretId": "super-id",
              "secretToken": "super-secret-token",
              "ipSource": "internet"
            }"#,
        )
        .unwrap();

        let status = read_local_ddns_status(
            Some(&cfg_path.to_string_lossy()),
            &root,
            &data,
        );
        let text = status.to_string();
        assert!(text.contains("No update has run yet."));
        assert!(!text.contains("super-secret-token"));
        assert!(!text.contains("super-id"));

        std::fs::write(
            ddns_dir.join("ddns-state.json"),
            r#"{"schemaVersion":1,"provider":"tencent-dnspod","wanIp":"192.0.2.7","updated":true}"#,
        )
        .unwrap();
        let loaded = read_local_ddns_status(Some(&cfg_path.to_string_lossy()), &root, &data);
        assert_eq!(loaded["wanIp"], "192.0.2.7");

        let missing = read_local_ddns_status(None, &root, &root.join("empty"));
        assert_eq!(missing["configured"], false);

        let _ = std::fs::remove_dir_all(&root);
    }
}
