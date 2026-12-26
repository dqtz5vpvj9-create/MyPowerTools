//! `mpt service list|status|start|stop|restart|reload|shutdown|quiesce|logs` over `ServiceManager` IPC.

use crate::args::{get_option, has_flag, positional_args, write_line_tolerant};
use crate::ipc_clients::ServiceManagerAdminClient;
use crate::paths::parse_optional_data_root;
use crate::redact::redact;
use crate::time_util::format_proto_timestamp;
use mpt_protocol::service;
use serde_json::{Value, json};
use std::io::Write;

/// Maps protobuf `UnitState` integer values to legacy PascalCase enum names.
pub fn format_unit_state(raw_state: i32) -> &'static str {
    match service::UnitState::try_from(raw_state).unwrap_or(service::UnitState::Unspecified) {
        service::UnitState::Unspecified => "Unspecified",
        service::UnitState::Inactive => "Inactive",
        service::UnitState::Activating => "Activating",
        service::UnitState::Active => "Active",
        service::UnitState::Degraded => "Degraded",
        service::UnitState::Failed => "Failed",
        service::UnitState::Deactivating => "Deactivating",
    }
}

/// Parses a case-insensitive `UnitState` filter flag value for `mpt service list --state`.
pub fn parse_unit_state_filter(raw: &str) -> Result<service::UnitState, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "any" | "all" | "unspecified" => Ok(service::UnitState::Unspecified),
        "inactive" => Ok(service::UnitState::Inactive),
        "activating" => Ok(service::UnitState::Activating),
        "active" => Ok(service::UnitState::Active),
        "degraded" => Ok(service::UnitState::Degraded),
        "failed" => Ok(service::UnitState::Failed),
        "deactivating" => Ok(service::UnitState::Deactivating),
        other => Err(format!(
            "Invalid --state '{other}'. Expected: inactive|activating|active|degraded|failed|deactivating."
        )),
    }
}

/// Returns true when the unit is an in-process embedded task (where `pid` is always `0`).
pub fn is_embedded_unit(unit: &service::UnitSnapshot) -> bool {
    unit.execution_mode.eq_ignore_ascii_case("embedded")
}

/// Returns true when the unit is actively running based on `state` (never `pid > 0`, because
/// built-in embedded units always report `pid == 0` and identify instances by `generation`).
pub fn is_unit_running(unit: &service::UnitSnapshot) -> bool {
    matches!(
        service::UnitState::try_from(unit.state).unwrap_or(service::UnitState::Unspecified),
        service::UnitState::Active | service::UnitState::Degraded
    )
}

/// Returns a stable instance identity string distinguishing embedded restarts (`pid == 0`) via `generation`.
pub fn unit_instance_identity(unit: &service::UnitSnapshot) -> String {
    if is_embedded_unit(unit) {
        format!("embedded:gen={}", unit.generation)
    } else {
        format!("process:pid={}:gen={}", unit.pid, unit.generation)
    }
}

fn readiness_json(unit: &service::UnitSnapshot) -> Value {
    let (ok, message, kind, address) = unit
        .readiness
        .as_ref()
        .map(|r| {
            (
                r.ok,
                r.message.as_str(),
                r.kind.as_str(),
                r.address.as_str(),
            )
        })
        .unwrap_or((false, "", "", ""));
    json!({
        "ok": ok,
        "message": message,
        "kind": kind,
        "address": address,
    })
}

/// Formats a `UnitSnapshot` for `list` output (preserves legacy keys plus `generation`/`executionMode`).
pub fn unit_list_json(unit: &service::UnitSnapshot) -> Value {
    json!({
        "unitId": unit.unit_id,
        "toolId": unit.tool_id,
        "displayName": unit.display_name,
        "state": format_unit_state(unit.state),
        "running": is_unit_running(unit),
        "pid": unit.pid,
        "generation": unit.generation,
        "executionMode": unit.execution_mode,
        "instanceIdentity": unit_instance_identity(unit),
        "startedAt": unit.started_at.as_ref().map(format_proto_timestamp),
        "version": unit.version,
        "autostart": unit.autostart,
        "restartPolicy": unit.restart_policy,
        "restartCount": unit.restart_count,
        "exitCode": unit.exit_code,
        "eventSeq": unit.event_seq,
        "lastError": unit.last_error,
        "readiness": readiness_json(unit),
    })
}

/// Formats a `UnitSnapshot` for `status|start|stop|restart` output (preserves legacy keys plus `generation`/`executionMode`).
pub fn unit_op_json(unit: &service::UnitSnapshot) -> Value {
    json!({
        "unitId": unit.unit_id,
        "toolId": unit.tool_id,
        "state": format_unit_state(unit.state),
        "running": is_unit_running(unit),
        "pid": unit.pid,
        "generation": unit.generation,
        "executionMode": unit.execution_mode,
        "instanceIdentity": unit_instance_identity(unit),
        "startedAt": unit.started_at.as_ref().map(format_proto_timestamp),
        "autostart": unit.autostart,
        "restartPolicy": unit.restart_policy,
        "restartCount": unit.restart_count,
        "exitCode": unit.exit_code,
        "eventSeq": unit.event_seq,
        "lastError": unit.last_error,
        "readiness": readiness_json(unit),
    })
}

fn emit_unit_warnings<W: Write + ?Sized>(unit: &service::UnitSnapshot, stderr: &mut W) {
    let state = service::UnitState::try_from(unit.state).unwrap_or(service::UnitState::Unspecified);
    if matches!(state, service::UnitState::Failed | service::UnitState::Degraded) {
        let detail = if unit.last_error.is_empty() {
            unit.readiness
                .as_ref()
                .map(|r| r.message.as_str())
                .unwrap_or("")
        } else {
            unit.last_error.as_str()
        };
        if detail.is_empty() {
            write_line_tolerant(
                stderr,
                &format!(
                    "Warning: unit '{}' is {}.",
                    unit.unit_id,
                    format_unit_state(unit.state)
                ),
            );
        } else {
            write_line_tolerant(
                stderr,
                &format!(
                    "Warning: unit '{}' is {}: {}",
                    unit.unit_id,
                    format_unit_state(unit.state),
                    redact(detail)
                ),
            );
        }
    } else if !unit.last_error.is_empty() {
        write_line_tolerant(
            stderr,
            &format!(
                "Warning: unit '{}' last error: {}",
                unit.unit_id,
                redact(&unit.last_error)
            ),
        );
    }
}

/// Handles `mpt service ...`.
pub async fn run_service<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let operation = args
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "list".to_owned());
    let rest = args.get(1..).unwrap_or(&[]);
    let json_mode = has_flag(args, "--json");

    let endpoint = get_option(args, "--endpoint-address")
        .or_else(|| get_option(args, "--service-endpoint"));
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));

    let state_filter = if operation == "list" {
        match get_option(rest, "--state") {
            Some(raw) => match parse_unit_state_filter(raw) {
                Ok(s) => s,
                Err(msg) => {
                    write_line_tolerant(stderr, &msg);
                    return 2;
                }
            },
            None => service::UnitState::Unspecified,
        }
    } else {
        service::UnitState::Unspecified
    };
    let tool_filter = if operation == "list" {
        get_option(rest, "--tool").unwrap_or("")
    } else {
        ""
    };

    let mut client =
        match ServiceManagerAdminClient::connect(endpoint, data_root.as_deref(), None).await {
            Ok(c) => c,
            Err(err) => {
                write_line_tolerant(
                    stderr,
                    &format!("ServiceManager request failed: {}", redact(&err.to_string())),
                );
                return 1;
            }
        };

    match operation.as_str() {
        "list" => match client.list_units(tool_filter, state_filter).await {
            Ok(resp) => {
                let units: Vec<Value> = resp.units.iter().map(unit_list_json).collect();
                write_line_tolerant(
                    stdout,
                    &serde_json::to_string_pretty(&units).unwrap_or_default(),
                );
                0
            }
            Err(err) => {
                write_line_tolerant(
                    stderr,
                    &format!("ServiceManager request failed: {}", redact(err.message())),
                );
                1
            }
        },
        "status" | "start" | "stop" | "restart" => {
            let Some(unit_id) = positional_args(rest).into_iter().next() else {
                write_line_tolerant(stderr, &format!("mpt service {operation} <unit-id>"));
                return 2;
            };
            let result = match operation.as_str() {
                "status" => client.get_unit(unit_id).await,
                "start" => client.start(unit_id).await,
                "stop" => client.stop(unit_id).await,
                _ => client.restart(unit_id).await,
            };
            match result {
                Ok(snapshot) => {
                    write_line_tolerant(
                        stdout,
                        &serde_json::to_string_pretty(&unit_op_json(&snapshot)).unwrap_or_default(),
                    );
                    emit_unit_warnings(&snapshot, stderr);
                    0
                }
                Err(err) => {
                    write_line_tolerant(
                        stderr,
                        &format!("ServiceManager request failed: {}", redact(err.message())),
                    );
                    1
                }
            }
        }
        "reload" => match client.reload().await {
            Ok(resp) => {
                if json_mode {
                    write_line_tolerant(stdout, &json!({ "units": resp.unit_count }).to_string());
                } else {
                    write_line_tolerant(stdout, &format!("units={}", resp.unit_count));
                }
                0
            }
            Err(err) => {
                write_line_tolerant(
                    stderr,
                    &format!("ServiceManager request failed: {}", redact(err.message())),
                );
                1
            }
        },
        "shutdown" => match client.shutdown().await {
            Ok(ok) => {
                if json_mode {
                    write_line_tolerant(stdout, &json!({ "shutdown": ok }).to_string());
                } else {
                    write_line_tolerant(stdout, &format!("shutdown={ok}"));
                }
                if ok { 0 } else { 1 }
            }
            Err(err) => {
                write_line_tolerant(
                    stderr,
                    &format!("ServiceManager request failed: {}", redact(err.message())),
                );
                1
            }
        },
        "quiesce" => {
            let units = match client.list_units("", service::UnitState::Unspecified).await {
                Ok(r) => r.units,
                Err(err) => {
                    write_line_tolerant(
                        stderr,
                        &format!("ServiceManager request failed: {}", redact(err.message())),
                    );
                    return 1;
                }
            };
            let mut failures = Vec::new();
            for unit in &units {
                if let Err(err) = client.stop(&unit.unit_id).await {
                    failures.push(format!("{}: {}", unit.unit_id, redact(err.message())));
                }
            }
            let shutdown_ok = match client.shutdown().await {
                Ok(ok) => ok,
                Err(err) => {
                    write_line_tolerant(
                        stderr,
                        &format!("ServiceManager request failed: {}", redact(err.message())),
                    );
                    return 1;
                }
            };
            let quiesced = units.len().saturating_sub(failures.len());
            if json_mode {
                write_line_tolerant(
                    stdout,
                    &json!({
                        "quiesced": quiesced,
                        "shutdown": shutdown_ok,
                        "failures": failures,
                    })
                    .to_string(),
                );
            } else {
                write_line_tolerant(
                    stdout,
                    &format!("quiesced={quiesced}; shutdown={shutdown_ok}"),
                );
            }
            for failure in &failures {
                write_line_tolerant(stderr, &format!("Service Unit shutdown failed: {failure}"));
            }
            if shutdown_ok && failures.is_empty() { 0 } else { 1 }
        }
        "logs" => {
            let Some(unit_id) = positional_args(rest).into_iter().next() else {
                write_line_tolerant(
                    stderr,
                    "mpt service logs <unit-id> [--tail <lines>] [--json]",
                );
                return 2;
            };
            let tail_lines = match get_option(rest, "--tail") {
                Some(raw) => match raw.trim().parse::<u32>() {
                    Ok(n) => n,
                    Err(_) => {
                        write_line_tolerant(stderr, "--tail must be a non-negative integer.");
                        return 2;
                    }
                },
                None => 200,
            };
            let mut stream = match client.tail_logs(unit_id, tail_lines).await {
                Ok(s) => s,
                Err(err) => {
                    write_line_tolerant(
                        stderr,
                        &format!("ServiceManager request failed: {}", redact(err.message())),
                    );
                    return 1;
                }
            };
            loop {
                tokio::select! {
                    biased;
                    _ = tokio::signal::ctrl_c() => return 130,
                    msg = stream.message() => match msg {
                        Ok(Some(entry)) => {
                            let ts = entry
                                .time
                                .as_ref()
                                .map(format_proto_timestamp)
                                .unwrap_or_default();
                            if json_mode {
                                write_line_tolerant(
                                    stdout,
                                    &json!({
                                        "time": ts,
                                        "level": entry.level,
                                        "category": entry.category,
                                        "stream": entry.stream,
                                        "message": entry.message,
                                    })
                                    .to_string(),
                                );
                            } else {
                                write_line_tolerant(
                                    stdout,
                                    &format!("{ts} [{}] ({}) {}", entry.level, entry.stream, entry.message),
                                );
                            }
                        }
                        Ok(None) => return 0,
                        Err(err) => {
                            write_line_tolerant(
                                stderr,
                                &format!("ServiceManager request failed: {}", redact(err.message())),
                            );
                            return 1;
                        }
                    }
                }
            }
        }
        _ => {
            write_line_tolerant(
                stderr,
                "mpt service list|status|start|stop|restart|reload|shutdown|quiesce|logs [unit-id]",
            );
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_unit_states_and_json_contract() {
        assert_eq!(format_unit_state(service::UnitState::Active as i32), "Active");
        assert_eq!(format_unit_state(service::UnitState::Degraded as i32), "Degraded");
        assert_eq!(format_unit_state(99), "Unspecified");

        let snap = service::UnitSnapshot {
            unit_id: "ddns.service".to_owned(),
            tool_id: "ddns".to_owned(),
            display_name: "DDNS".to_owned(),
            state: service::UnitState::Active as i32,
            pid: 4242,
            version: "1.0.0".to_owned(),
            autostart: true,
            restart_count: 1,
            last_error: String::new(),
            readiness: Some(service::UnitReadiness {
                ok: true,
                message: "ready".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let list_val = unit_list_json(&snap);
        assert_eq!(list_val["unitId"], "ddns.service");
        assert_eq!(list_val["state"], "Active");
        assert_eq!(list_val["readiness"]["ok"], true);
        let op_val = unit_op_json(&snap);
        assert!(op_val.get("displayName").is_none());
        assert_eq!(op_val["pid"], 4242);
        assert_eq!(op_val["running"], true);
        assert_eq!(parse_unit_state_filter("active").unwrap(), service::UnitState::Active);
        assert!(parse_unit_state_filter("bogus").is_err());
    }

    #[test]
    fn embedded_units_with_pid_zero_are_running_and_tracked_by_generation() {
        let gen1 = service::UnitSnapshot {
            unit_id: "remote-notifications.service".to_owned(),
            tool_id: "remote-notifications".to_owned(),
            display_name: "Remote Notifications".to_owned(),
            state: service::UnitState::Active as i32,
            pid: 0,
            execution_mode: "embedded".to_owned(),
            generation: 1,
            readiness: Some(service::UnitReadiness {
                ok: true,
                message: "ready".to_owned(),
                kind: "none".to_owned(),
                address: String::new(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut gen2 = gen1.clone();
        gen2.generation = 2;

        assert!(is_embedded_unit(&gen1));
        assert!(is_unit_running(&gen1));
        assert_ne!(unit_instance_identity(&gen1), unit_instance_identity(&gen2));

        let json1 = unit_list_json(&gen1);
        assert_eq!(json1["pid"], 0);
        assert_eq!(json1["running"], true);
        assert_eq!(json1["executionMode"], "embedded");
        assert_eq!(json1["generation"], 1);
        assert_eq!(json1["readiness"]["kind"], "none");

        let mut stopped = gen2.clone();
        stopped.state = service::UnitState::Inactive as i32;
        assert!(!is_unit_running(&stopped));

        let mut warn_err = Vec::new();
        let mut failed = gen2;
        failed.state = service::UnitState::Failed as i32;
        failed.last_error = "token=secret123 failed".to_owned();
        emit_unit_warnings(&failed, &mut warn_err);
        let warn_text = String::from_utf8(warn_err).unwrap();
        assert!(warn_text.contains("Failed"));
        assert!(warn_text.contains("token=****"));
        assert!(!warn_text.contains("secret123"));
    }

    #[test]
    fn positional_unit_id_skips_preceding_option_values() {
        let args: Vec<String> = ["--data-root", "/tmp/d", "--tail", "50", "ddns.service"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(positional_args(&args), vec!["ddns.service"]);
    }
}
