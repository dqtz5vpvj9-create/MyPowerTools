//! `mpt broker audit|portproxy|secret` over HostControl IPC and local redacted audit log fallback.

use crate::args::{get_option, has_flag, write_line_tolerant};
use crate::commands::format_command_outcome;
use crate::ipc_clients::{HostControlClient, new_invocation_id};
use crate::paths::{parse_optional_data_root, resolve_data_root};
use crate::redact::redact;
use crate::time_util::format_proto_timestamp;
use crate::tool::host_endpoint_option;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocalAuditEntry {
    #[serde(alias = "AuditId", default)]
    audit_id: String,
    #[serde(alias = "Time", default)]
    time: String,
    #[serde(alias = "ModuleId", default)]
    module_id: String,
    #[serde(alias = "ActionId", default)]
    action_id: String,
    #[serde(alias = "PermissionLevel", default)]
    permission_level: String,
    #[serde(alias = "Result", default)]
    result: String,
    #[serde(alias = "Scope", default)]
    scope: String,
    #[serde(alias = "Reason", default)]
    reason: String,
    #[serde(alias = "RequiresBroker", default)]
    requires_broker: bool,
    #[serde(alias = "Rollback", default)]
    rollback: String,
}

/// Handles `mpt broker <audit|portproxy|secret> ...`.
pub async fn run_broker<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let subcommand = args.first().map(String::as_str).unwrap_or("audit");
    let rest = args.get(1..).unwrap_or(&[]);
    match subcommand {
        "audit" => broker_audit(rest, stdout, stderr).await,
        "portproxy" => broker_portproxy(rest, stdout, stderr).await,
        "secret" => broker_secret(rest, stdout, stderr).await,
        _ => {
            write_line_tolerant(stderr, "mpt broker <audit|portproxy|secret> [options]");
            2
        }
    }
}

async fn broker_audit<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let json_mode = has_flag(args, "--json");
    let limit = get_option(args, "--limit")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(50)
        .max(1);
    let module_filter = get_option(args, "--module").unwrap_or("");
    let action_filter = get_option(args, "--action").unwrap_or("");
    let endpoint = host_endpoint_option(args);
    let data_root_opt = get_option(args, "--data-root");
    let data_root_buf = parse_optional_data_root(data_root_opt);

    match HostControlClient::connect(endpoint, data_root_buf.as_deref()).await {
        Ok(mut client) => match client
            .list_broker_audit(limit, module_filter, action_filter)
            .await
        {
            Ok(resp) => {
                if json_mode {
                    let items: Vec<_> = resp
                        .entries
                        .iter()
                        .map(|e| {
                            json!({
                                "auditId": e.audit_id,
                                "time": e.time.as_ref().map(format_proto_timestamp),
                                "moduleId": e.module_id,
                                "actionId": e.action_id,
                                "permissionLevel": e.permission_level,
                                "result": e.result,
                                "scope": redact(&e.scope),
                                "reason": redact(&e.reason),
                                "requiresBroker": e.requires_broker,
                                "rollback": e.rollback,
                            })
                        })
                        .collect();
                    write_line_tolerant(
                        stdout,
                        &serde_json::to_string_pretty(&items).unwrap_or_default(),
                    );
                } else {
                    for entry in resp.entries {
                        let time = entry
                            .time
                            .as_ref()
                            .map(format_proto_timestamp)
                            .unwrap_or_default();
                        write_line_tolerant(
                            stdout,
                            &format!(
                                "{time} {} {} {} {}",
                                entry.module_id,
                                entry.action_id,
                                entry.result,
                                redact(&entry.scope)
                            ),
                        );
                    }
                }
                return 0;
            }
            Err(status) => {
                if endpoint.is_some() {
                    write_line_tolerant(
                        stderr,
                        &format!("Broker audit request failed: {}", redact(status.message())),
                    );
                    return 1;
                }
                write_line_tolerant(
                    stderr,
                    &format!(
                        "Runner unavailable ({}). Reading local broker audit files only.",
                        redact(status.message())
                    ),
                );
            }
        },
        Err(err) => {
            if endpoint.is_some() {
                write_line_tolerant(
                    stderr,
                    &format!("Broker audit request failed: {}", redact(&err.to_string())),
                );
                return 1;
            }
            write_line_tolerant(
                stderr,
                "Runner unavailable. Reading local broker audit files only.",
            );
        }
    }

    let data_root = match resolve_data_root(data_root_opt) {
        Ok(d) => d,
        Err(err) => {
            write_line_tolerant(stderr, &err.to_string());
            return 1;
        }
    };
    // Read both mpt-core's `Audit/broker-audit.jsonl` and legacy `logs/broker-audit.jsonl`.
    let audit_paths = [
        data_root.join("Audit").join("broker-audit.jsonl"),
        data_root.join("logs").join("broker-audit.jsonl"),
    ];
    let entries = read_local_audit_entries_from_paths(
        &audit_paths,
        module_filter,
        action_filter,
        limit as usize,
    );
    if json_mode {
        let items: Vec<_> = entries
            .iter()
            .map(|e| {
                json!({
                    "auditId": e.audit_id,
                    "time": e.time,
                    "moduleId": e.module_id,
                    "actionId": e.action_id,
                    "permissionLevel": e.permission_level,
                    "result": e.result,
                    "scope": redact(&e.scope),
                    "reason": redact(&e.reason),
                    "requiresBroker": e.requires_broker,
                    "rollback": e.rollback,
                })
            })
            .collect();
        write_line_tolerant(
            stdout,
            &serde_json::to_string_pretty(&items).unwrap_or_default(),
        );
    } else {
        for entry in entries {
            write_line_tolerant(
                stdout,
                &format!(
                    "{} {} {} {} {}",
                    entry.time,
                    entry.module_id,
                    entry.action_id,
                    entry.result,
                    redact(&entry.scope)
                ),
            );
        }
    }
    0
}

fn read_local_audit_entries_from_paths(
    paths: &[PathBuf],
    module_filter: &str,
    action_filter: &str,
    limit: usize,
) -> Vec<LocalAuditEntry> {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    for path in paths {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<LocalAuditEntry>(trimmed) else {
                continue;
            };
            if !module_filter.is_empty() && !entry.module_id.eq_ignore_ascii_case(module_filter) {
                continue;
            }
            if !action_filter.is_empty() && !entry.action_id.eq_ignore_ascii_case(action_filter) {
                continue;
            }
            if !entry.audit_id.is_empty() && !seen_ids.insert(entry.audit_id.clone()) {
                continue;
            }
            out.push(entry);
        }
    }
    if out.len() > limit {
        out.drain(0..out.len() - limit);
    }
    out
}

/// Registered read-only `mpt-core` catalog command used by `mpt broker portproxy list`.
pub const PORTPROXY_LIST_COMMAND: &str = "adb-forwarder.portproxy.list";

/// Builds the read-only `(command_id, args)` payload sent to `HostControl::ExecuteCommand`
/// for `mpt broker portproxy list`.
pub fn build_portproxy_list_request() -> (&'static str, serde_json::Value) {
    (PORTPROXY_LIST_COMMAND, json!({}))
}

fn format_portproxy_list_summary(summary: &str, json_mode: bool) -> (String, bool) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(summary) else {
        return (summary.to_owned(), true);
    };
    let Some(data) = value.get("data").and_then(serde_json::Value::as_object) else {
        return (summary.to_owned(), true);
    };
    let available = data.get("available").and_then(serde_json::Value::as_bool);
    let exit_code = data.get("exitCode").and_then(serde_json::Value::as_i64);
    if available == Some(false) || exit_code.is_some_and(|code| code != 0) {
        if json_mode {
            let mut sanitized = value;
            let mut redacted_data_summary = None;
            if let Some(data_obj) = sanitized
                .get_mut("data")
                .and_then(serde_json::Value::as_object_mut)
            {
                for field in ["stderr", "stdout"] {
                    let redacted = data_obj
                        .get(field)
                        .and_then(serde_json::Value::as_str)
                        .map(redact);
                    if let Some(text) = redacted {
                        data_obj.insert(field.to_owned(), json!(text));
                    }
                }
                redacted_data_summary = serde_json::to_string(data_obj).ok();
            }
            if let Some(encoded) = redacted_data_summary
                && sanitized
                    .get("summary")
                    .is_some_and(serde_json::Value::is_string)
            {
                sanitized["summary"] = json!(encoded);
            }
            return (serde_json::to_string(&sanitized).unwrap_or_default(), false);
        }
        let stderr = data
            .get("stderr")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim();
        let stdout = data
            .get("stdout")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim();
        let detail = if !stderr.is_empty() {
            stderr.to_owned()
        } else if !stdout.is_empty() {
            stdout.to_owned()
        } else if let Some(code) = exit_code {
            format!("netsh exited with code {code}.")
        } else {
            "Windows portproxy listing is unavailable.".to_owned()
        };
        return (redact(&detail), false);
    }
    if json_mode {
        return (summary.to_owned(), true);
    }
    let Some(rules) = data.get("rules").and_then(serde_json::Value::as_array) else {
        return (summary.to_owned(), true);
    };
    let mut lines = Vec::with_capacity(rules.len() + 1);
    for rule in rules {
        let (Some(listen_addr), Some(listen_port), Some(connect_addr), Some(connect_port)) = (
            rule.get("listenAddress").and_then(serde_json::Value::as_str),
            rule.get("listenPort").and_then(serde_json::Value::as_u64),
            rule.get("connectAddress")
                .and_then(serde_json::Value::as_str),
            rule.get("connectPort").and_then(serde_json::Value::as_u64),
        ) else {
            return (summary.to_owned(), true);
        };
        lines.push(format!(
            "{listen_addr}:{listen_port} -> {connect_addr}:{connect_port}"
        ));
    }
    lines.push(format!("{} portproxy rule(s).", rules.len()));
    (lines.join("\n"), true)
}

async fn broker_portproxy<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let subcommand = args.first().map(String::as_str).unwrap_or("list");
    if !subcommand.eq_ignore_ascii_case("list") {
        write_line_tolerant(
            stdout,
            "Portproxy writes are accepted only through the installed ElevatedBroker approval workflow.",
        );
        return 2;
    }

    if !cfg!(target_os = "windows") {
        write_line_tolerant(stderr, "broker portproxy is supported only on Windows.");
        return 1;
    }

    let json_mode = has_flag(args, "--json");
    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));
    let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(
                stderr,
                &format!(
                    "broker portproxy list requires running HostControl ({PORTPROXY_LIST_COMMAND}): {}",
                    redact(&err.to_string())
                ),
            );
            return 1;
        }
    };
    let (command_id, payload) = build_portproxy_list_request();
    match client
        .execute_command(&new_invocation_id(), command_id, &payload)
        .await
    {
        Ok(resp) if resp.state == "succeeded" => {
            let (output, ok) = format_portproxy_list_summary(&resp.summary, json_mode);
            if ok {
                write_line_tolerant(stdout, &output);
                0
            } else {
                if json_mode {
                    write_line_tolerant(stdout, &output);
                } else {
                    write_line_tolerant(stderr, &output);
                }
                1
            }
        }
        Ok(resp) => {
            write_line_tolerant(
                stderr,
                &redact(&format_command_outcome(
                    &resp.state,
                    &resp.summary,
                    &resp.error_message,
                )),
            );
            1
        }
        Err(status) if status.code() == tonic::Code::NotFound => {
            write_line_tolerant(
                stderr,
                &format!("Command '{PORTPROXY_LIST_COMMAND}' is not implemented by mpt-core."),
            );
            3
        }
        Err(status) => {
            write_line_tolerant(stderr, &redact(status.message()));
            1
        }
    }
}

async fn broker_secret<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let subcommand = args.first().map(String::as_str).unwrap_or("self-test");
    if !subcommand.eq_ignore_ascii_case("self-test") {
        write_line_tolerant(
            stdout,
            "mpt broker secret self-test [--module <id>] [--name <name>] [--reason <text>]",
        );
        return 2;
    }

    let module_id = get_option(args, "--module").unwrap_or("cli.secret-self-test");
    let name_owned = format!("self-test-{}", new_invocation_id());
    let name = get_option(args, "--name").unwrap_or(&name_owned);
    let reason = get_option(args, "--reason").unwrap_or("CLI broker secret self-test");
    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));

    let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(
                stderr,
                &format!(
                    "broker secret self-test requires running HostControl (broker.secret.self-test): {}",
                    redact(&err.to_string())
                ),
            );
            return 1;
        }
    };
    let payload = json!({
        "moduleId": module_id,
        "name": name,
        "reason": reason,
    });
    match client
        .execute_command(&new_invocation_id(), "broker.secret.self-test", &payload)
        .await
    {
        Ok(resp) if resp.state == "succeeded" => {
            write_line_tolerant(stdout, &resp.summary);
            0
        }
        Ok(resp) => {
            write_line_tolerant(
                stderr,
                &redact(&format_command_outcome(
                    &resp.state,
                    &resp.summary,
                    &resp.error_message,
                )),
            );
            1
        }
        Err(status) if status.code() == tonic::Code::NotFound => {
            write_line_tolerant(
                stderr,
                "Command 'broker.secret.self-test' is not implemented by mpt-core.",
            );
            3
        }
        Err(status) => {
            write_line_tolerant(stderr, &redact(status.message()));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn reads_and_redacts_local_audit_log_entries() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mpt-cli-audit-{}-{nanos}", std::process::id()));
        let logs = root.join("logs");
        let audit_dir = root.join("Audit");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&audit_dir).unwrap();
        std::fs::write(
            audit_dir.join("broker-audit.jsonl"),
            r#"{"AuditId":"a-1","Time":"2026-12-26T00:00:00Z","ModuleId":"demo","ActionId":"save","Result":"ok","Scope":"token=secret123","Reason":"test"}"#,
        )
        .unwrap();
        std::fs::write(
            logs.join("broker-audit.jsonl"),
            r#"{"AuditId":"a-1","Time":"2026-12-26T00:00:00Z","ModuleId":"demo","ActionId":"save","Result":"ok","Scope":"token=secret123"}
{"AuditId":"a-2","Time":"2026-12-26T00:00:01Z","ModuleId":"other","ActionId":"read","Result":"ok","Scope":"clean"}"#,
        )
        .unwrap();

        let mut out = Vec::new();
        let code = broker_audit(
            &[
                "--data-root".to_owned(),
                root.to_string_lossy().into_owned(),
                "--module".to_owned(),
                "demo".to_owned(),
            ],
            &mut out,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("demo save ok token=****"));
        assert!(!text.contains("secret123"));
        assert!(!text.contains("other"));

        let mut proxy_out = Vec::new();
        let code = broker_portproxy(&["apply".to_owned()], &mut proxy_out, &mut Vec::new()).await;
        assert_eq!(code, 2);

        let _ = std::fs::remove_dir_all(&root);
    }
}
