//! `mpt runner ping|autostart|process` over HostControl IPC.

use crate::args::{get_option, has_flag, positional_args, write_line_tolerant};
use crate::commands::format_command_outcome;
use crate::ipc_clients::{HostControlClient, new_invocation_id};
use crate::paths::parse_optional_data_root;
use crate::redact::redact;
use crate::time_util::{format_proto_timestamp, now_utc, parse_rfc3339, to_proto_timestamp};
use crate::tool::host_endpoint_option;
use prost_types::Timestamp;
use serde_json::json;
use std::io::Write;
use std::time::Duration;

/// Handles `mpt runner [ping|autostart|process] ...`.
pub async fn run_runner<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let subcommand = args.first().map(String::as_str).unwrap_or("autostart");
    let rest = args.get(1..).unwrap_or(&[]);
    match subcommand {
        "ping" => runner_ping(rest, stdout, stderr).await,
        "autostart" => runner_autostart(rest, stdout, stderr).await,
        "process" => runner_process(rest, stdout, stderr).await,
        _ => {
            write_line_tolerant(stderr, "mpt runner <ping|autostart|process> [options]");
            2
        }
    }
}

async fn runner_ping<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));
    let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(
                stderr,
                &format!("Runner HostControl did not respond. {}", redact(&err.to_string())),
            );
            return 1;
        }
    };
    match client.ping(Duration::from_secs(5)).await {
        Ok(resp) if resp.state == "running" => {
            if has_flag(args, "--json") {
                write_line_tolerant(
                    stdout,
                    &json!({
                        "state": resp.state,
                        "runnerVersion": resp.runner_version,
                    })
                    .to_string(),
                );
            } else {
                write_line_tolerant(stdout, "running");
            }
            0
        }
        Ok(resp) => {
            write_line_tolerant(
                stderr,
                &format!("Runner HostControl reported state '{}'.", resp.state),
            );
            1
        }
        Err(status) => {
            write_line_tolerant(
                stderr,
                &format!("Runner HostControl did not respond. {}", redact(status.message())),
            );
            1
        }
    }
}

async fn runner_autostart<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let positional = positional_args(args);
    let action = positional
        .first()
        .copied()
        .unwrap_or("status")
        .to_ascii_lowercase();
    let id = get_option(args, "--id").unwrap_or("MyPowerTools.Runner");
    let reason_owned = format!("CLI runner autostart {action}");
    let reason = get_option(args, "--reason").unwrap_or(&reason_owned);

    if !matches!(action.as_str(), "status" | "enable" | "disable") {
        write_line_tolerant(
            stdout,
            "mpt runner autostart [status|enable|disable] [--id <id>] [--command <command>] [--dry-run]",
        );
        return 2;
    }

    if has_flag(args, "--dry-run") && action != "status" {
        if action == "enable" {
            let cmd = get_option(args, "--command").unwrap_or("mpt-runner");
            write_line_tolerant(stdout, &format!("{id}: dry-run enable {cmd}"));
        } else {
            write_line_tolerant(stdout, &format!("{id}: dry-run disable"));
        }
        return 0;
    }

    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));
    let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(
                stderr,
                &format!(
                    "Runner autostart requires live HostControl: {}",
                    redact(&err.to_string())
                ),
            );
            return 1;
        }
    };

    let command_id = format!("host.runner.autostart.{action}");
    let payload = json!({
        "id": id,
        "command": get_option(args, "--command"),
        "reason": reason,
    });
    match client
        .execute_command(&new_invocation_id(), &command_id, &payload)
        .await
    {
        Ok(resp) => {
            write_line_tolerant(
                stdout,
                &format_command_outcome(&resp.state, &resp.summary, &resp.error_message),
            );
            if resp.state == "succeeded" { 0 } else { 1 }
        }
        Err(status) if status.code() == tonic::Code::NotFound => {
            write_line_tolerant(
                stderr,
                &format!(
                    "Command '{command_id}' is unavailable on this MyPowerTools core."
                ),
            );
            3
        }
        Err(status) => {
            write_line_tolerant(
                stderr,
                &format!(
                    "Runner autostart request failed: {}",
                    redact(status.message())
                ),
            );
            1
        }
    }
}

async fn runner_process<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let positional = positional_args(args);
    let action = positional
        .first()
        .copied()
        .unwrap_or("restart")
        .to_ascii_lowercase();
    if !matches!(action.as_str(), "restart" | "pause" | "resume") {
        write_line_tolerant(
            stdout,
            "mpt runner process <restart|pause|resume> <transport-kind> <pool-key> [--reason <reason>] [--until <iso-8601>] [--duration-minutes <minutes>]",
        );
        return 2;
    }

    let json_mode = has_flag(args, "--json");
    let mut transport_kind = positional.get(1).copied().map(ToOwned::to_owned);
    let mut pool_key = positional.get(2).copied().map(ToOwned::to_owned);
    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));
    let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(stderr, &redact(&err.to_string()));
            return 1;
        }
    };

    if transport_kind.as_deref() == Some(".") && pool_key.is_none() {
        match client.get_runtime_diagnostics().await {
            Ok(diag) => {
                let Some(proc_info) = diag.processes.first() else {
                    write_line_tolerant(stdout, "No runtime process pool is active.");
                    return 1;
                };
                transport_kind = Some(proc_info.transport_kind.clone());
                pool_key = Some(proc_info.pool_key.clone());
            }
            Err(status) => {
                write_line_tolerant(stderr, &redact(status.message()));
                return 1;
            }
        }
    }

    let (Some(tk), Some(pk)) = (transport_kind.as_deref(), pool_key.as_deref()) else {
        write_line_tolerant(
            stdout,
            "mpt runner process <restart|pause|resume> <transport-kind> <pool-key>|. [--reason <reason>] [--until <iso-8601>] [--duration-minutes <minutes>] [--json]",
        );
        return 2;
    };

    if action == "pause" || action == "resume" {
        let paused = action == "pause";
        let reason = get_option(args, "--reason").unwrap_or("CLI runtime process policy change");
        let expires_at = match parse_policy_expires_at(
            get_option(args, "--until"),
            get_option(args, "--duration-minutes"),
            paused,
            now_utc().0,
        ) {
            Ok(ts) => ts,
            Err(msg) => {
                write_line_tolerant(stdout, &msg);
                return 2;
            }
        };
        return match client
            .set_runtime_process_restart_policy(tk, pk, paused, reason, "cli", expires_at)
            .await
        {
            Ok(policy) => {
                if json_mode {
                    let obj = json!({
                        "success": policy.success,
                        "transportKind": policy.transport_kind,
                        "poolKey": policy.pool_key,
                        "state": policy.state,
                        "restartPolicy": policy.restart_policy,
                        "message": policy.message,
                        "moduleIds": policy.module_ids,
                        "expiresAt": policy.expires_at.as_ref().map(format_proto_timestamp),
                    });
                    write_line_tolerant(stdout, &obj.to_string());
                } else {
                    write_line_tolerant(
                        stdout,
                        &format!(
                            "{} {}: {} {}",
                            policy.transport_kind, policy.pool_key, policy.state, policy.message
                        ),
                    );
                    if let Some(exp) = policy.expires_at.as_ref() {
                        write_line_tolerant(
                            stdout,
                            &format!("expires: {}", format_proto_timestamp(exp)),
                        );
                    }
                    if !policy.module_ids.is_empty() {
                        write_line_tolerant(
                            stdout,
                            &format!("modules: {}", policy.module_ids.join(",")),
                        );
                    }
                }
                if policy.success { 0 } else { 1 }
            }
            Err(status) => {
                write_line_tolerant(stderr, &redact(status.message()));
                1
            }
        };
    }

    match client.restart_runtime_process(tk, pk).await {
        Ok(res) => {
            if json_mode {
                let obj = json!({
                    "success": res.success,
                    "transportKind": res.transport_kind,
                    "poolKey": res.pool_key,
                    "state": res.state,
                    "message": res.message,
                    "moduleIds": res.module_ids,
                });
                write_line_tolerant(stdout, &obj.to_string());
            } else {
                write_line_tolerant(
                    stdout,
                    &format!(
                        "{} {}: {} {}",
                        res.transport_kind, res.pool_key, res.state, res.message
                    ),
                );
                if !res.module_ids.is_empty() {
                    write_line_tolerant(
                        stdout,
                        &format!("modules: {}", res.module_ids.join(",")),
                    );
                }
            }
            if res.success { 0 } else { 1 }
        }
        Err(status) => {
            write_line_tolerant(stderr, &redact(status.message()));
            1
        }
    }
}

/// Validates `--until` and `--duration-minutes` for `runner process pause|resume`.
pub fn parse_policy_expires_at(
    until: Option<&str>,
    duration_minutes: Option<&str>,
    paused: bool,
    now_unix_seconds: i64,
) -> Result<Option<Timestamp>, String> {
    let until = until.filter(|s| !s.trim().is_empty());
    let duration = duration_minutes.filter(|s| !s.trim().is_empty());
    if !paused || (until.is_none() && duration.is_none()) {
        return Ok(None);
    }
    if until.is_some() && duration.is_some() {
        return Err("Use either --until or --duration-minutes.".to_owned());
    }
    if let Some(raw_min) = duration {
        let minutes = raw_min
            .parse::<i64>()
            .map_err(|_| "--duration-minutes must be a positive integer.".to_owned())?;
        if minutes <= 0 {
            return Err("--duration-minutes must be a positive integer.".to_owned());
        }
        let target = now_unix_seconds
            .checked_add(minutes.saturating_mul(60))
            .ok_or_else(|| "--duration-minutes overflows timestamp range.".to_owned())?;
        return Ok(Some(to_proto_timestamp(target, 0)));
    }
    let (secs, nanos) = parse_rfc3339(until.unwrap())?;
    if secs <= now_unix_seconds {
        return Err("--until must be in the future.".to_owned());
    }
    Ok(Some(to_proto_timestamp(secs, nanos)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_expiry_validates_conflicts_and_future_timestamps() {
        let now = 1_700_000_000i64;
        assert!(parse_policy_expires_at(None, None, true, now).unwrap().is_none());
        assert!(parse_policy_expires_at(Some("2030-01-01T00:00:00Z"), Some("5"), true, now).is_err());
        assert!(parse_policy_expires_at(None, Some("0"), true, now).is_err());
        assert!(parse_policy_expires_at(Some("2020-01-01T00:00:00Z"), None, true, now).is_err());
        let ts = parse_policy_expires_at(None, Some("30"), true, now).unwrap().unwrap();
        assert_eq!(ts.seconds, now + 1800);
        // resume ignores expiration flags
        assert!(parse_policy_expires_at(Some("bad"), Some("bad"), false, now).unwrap().is_none());
    }
}
