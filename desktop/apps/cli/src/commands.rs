//! `mpt run` supporting streaming execution, cancellation, unary mode, and opt-in stdio-jsonrpc.

use crate::args::{get_option, has_flag, positional_args, write_line_tolerant};
use crate::ipc_clients::{HostControlClient, new_invocation_id};
use crate::paths::{is_core_safe_id, make_absolute_lossy, parse_optional_data_root};
use crate::redact::redact;
use crate::stdio_jsonrpc::{StdioExecutionPolicy, execute_stdio_command};
use crate::tool::host_endpoint_option;
use crate::tools::read_tool_manifest_file;
use mpt_protocol::{host, struct_to_json};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

/// Formats a command response without duplicating identical `summary` and `error_message` fields
/// (`mpt-core` populates both with the error message on failure/cancellation).
pub fn format_command_outcome(state: &str, summary: &str, error_message: &str) -> String {
    if error_message.is_empty() {
        format!("{state}: {summary}")
    } else if summary.is_empty() || summary == error_message {
        format!("{state}: {error_message}")
    } else {
        format!("{state}: {summary} ({error_message})")
    }
}

/// Formats a `host::CommandExecutionResponse` as camelCase JSON.
pub fn command_response_json(command_id: &str, resp: &host::CommandExecutionResponse) -> Value {
    json!({
        "invocationId": resp.invocation_id,
        "commandId": command_id,
        "state": resp.state,
        "summary": resp.summary,
        "logCursor": resp.log_cursor,
        "errorCode": resp.error_code,
        "errorMessage": resp.error_message,
        "retryable": resp.retryable,
        "errorDetails": resp.error_details.as_ref().map(struct_to_json),
    })
}

/// Formats a streaming `host::CommandExecutionEvent` as camelCase JSON.
pub fn command_event_json(evt: &host::CommandExecutionEvent) -> Value {
    let final_json = evt.final_response.as_ref().map(|r| {
        json!({
            "invocationId": r.invocation_id,
            "state": r.state,
            "summary": r.summary,
            "logCursor": r.log_cursor,
            "errorCode": r.error_code,
            "errorMessage": r.error_message,
            "retryable": r.retryable,
            "errorDetails": r.error_details.as_ref().map(struct_to_json),
        })
    });
    json!({
        "invocationId": evt.invocation_id,
        "commandId": evt.command_id,
        "state": evt.state,
        "message": evt.message,
        "sequence": evt.sequence,
        "terminal": evt.terminal,
        "finalResponse": final_json,
    })
}

/// Resolves the authoritative state from a streaming event (preferring `final_response.state`).
pub fn resolve_stream_event_state(evt: &host::CommandExecutionEvent) -> &str {
    evt.final_response
        .as_ref()
        .map(|r| r.state.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(evt.state.as_str())
}

/// Handles `mpt run <command-id> [options]` and `mpt run --cancel <invocation-id>`.
pub async fn run_command<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let json_mode = has_flag(args, "--json");
    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));

    if let Some(cancel_id) = get_option(args, "--cancel") {
        let cancel_id = cancel_id.trim();
        if cancel_id.is_empty() || !is_core_safe_id(cancel_id) {
            write_line_tolerant(stderr, "mpt run --cancel <valid-invocation-id>");
            return 2;
        }
        return cancel_invocation(
            endpoint,
            data_root.as_deref(),
            cancel_id,
            json_mode,
            stdout,
            stderr,
        )
        .await;
    }

    let positional = positional_args(args);
    let Some(command_id) = positional.first().copied() else {
        write_line_tolerant(stdout, "mpt run <command-id>");
        return 2;
    };

    let cmd_args = match parse_command_args(args) {
        Ok(v) => v,
        Err(msg) => {
            write_line_tolerant(stderr, &msg);
            return 2;
        }
    };

    let invocation_id = match get_option(args, "--invocation-id").map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            if !is_core_safe_id(raw) {
                write_line_tolerant(
                    stderr,
                    "Invalid --invocation-id (must be 1..=128 ASCII alphanumeric or -._ without '..').",
                );
                return 2;
            }
            raw.to_owned()
        }
        _ => new_invocation_id(),
    };

    // Optional explicit opt-in direct execution for external stdio-jsonrpc tool manifests.
    if let Some(tool_path) = get_option(args, "--tool") {
        let allow_exec = has_flag(args, "--allow-stdio-exec");
        return run_external_stdio_tool(
            Path::new(tool_path),
            &invocation_id,
            command_id,
            &cmd_args,
            allow_exec,
            get_option(args, "--timeout"),
            json_mode,
            stdout,
            stderr,
        )
        .await;
    }

    let timeout = match parse_optional_timeout(get_option(args, "--timeout")) {
        Ok(t) => t,
        Err(msg) => {
            write_line_tolerant(stderr, &msg);
            return 2;
        }
    };

    let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(stderr, &err.to_string());
            return 1;
        }
    };

    if has_flag(args, "--no-stream") {
        return run_unary(
            &mut client,
            &invocation_id,
            command_id,
            &cmd_args,
            timeout,
            json_mode,
            stdout,
            stderr,
        )
        .await;
    }

    run_streaming(
        &mut client,
        &invocation_id,
        command_id,
        &cmd_args,
        timeout,
        json_mode,
        stdout,
        stderr,
    )
    .await
}

fn parse_command_args(args: &[String]) -> Result<Value, String> {
    let inline = get_option(args, "--args");
    let file = get_option(args, "--args-file");
    if inline.is_some() && file.is_some() {
        return Err("Use either --args or --args-file, not both.".to_owned());
    }
    let raw = if let Some(path) = file {
        std::fs::read_to_string(path)
            .map_err(|err| format!("Failed to read --args-file '{path}': {err}"))?
    } else if let Some(text) = inline {
        text.to_owned()
    } else {
        return Ok(json!({}));
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let parsed: Value = serde_json::from_str(clean)
        .map_err(|err| format!("Invalid JSON command arguments: {err}"))?;
    if !parsed.is_object() {
        return Err("Command arguments must be a JSON object.".to_owned());
    }
    Ok(parsed)
}

fn parse_optional_timeout(raw: Option<&str>) -> Result<Option<Duration>, String> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let secs = text
        .parse::<f64>()
        .map_err(|_| "--timeout must be a positive number of seconds.".to_owned())?;
    if !secs.is_finite() || secs <= 0.0 || secs > 86_400.0 {
        return Err("--timeout must be between 0 and 86400 seconds.".to_owned());
    }
    Ok(Some(Duration::from_secs_f64(secs)))
}

async fn cancel_invocation<W: Write + ?Sized, E: Write + ?Sized>(
    endpoint: Option<&str>,
    data_root: Option<&Path>,
    invocation_id: &str,
    json_mode: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let mut client = match HostControlClient::connect(endpoint, data_root).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(stderr, &err.to_string());
            return 1;
        }
    };
    match client.cancel_command(invocation_id).await {
        Ok(resp) => {
            if json_mode {
                let obj = json!({
                    "accepted": resp.accepted,
                    "invocationId": resp.invocation_id,
                    "state": resp.state,
                    "message": resp.message,
                });
                write_line_tolerant(stdout, &obj.to_string());
            } else {
                write_line_tolerant(
                    stdout,
                    &format!("{}: {} {}", resp.invocation_id, resp.state, resp.message),
                );
            }
            if resp.accepted { 0 } else { 1 }
        }
        Err(status) => {
            write_line_tolerant(stderr, &format!("Cancel failed: {}", status.message()));
            1
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_unary<W: Write + ?Sized, E: Write + ?Sized>(
    client: &mut HostControlClient,
    invocation_id: &str,
    command_id: &str,
    args: &Value,
    timeout: Option<Duration>,
    json_mode: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let mut cancel_client = client.clone();
    let deadline = timeout.map(|d| tokio::time::Instant::now() + d);

    let outcome = tokio::select! {
        biased;
        _ = tokio::signal::ctrl_c() => {
            if let Err(err) = cancel_client.cancel_command(invocation_id).await {
                write_line_tolerant(stderr, &format!("Warning: could not confirm cancellation: {}", redact(err.message())));
            }
            return emit_interrupted(invocation_id, command_id, "MPT_COMMAND_CANCELLED", "Command cancelled by Ctrl+C.", 130, json_mode, stdout, stderr);
        }
        _ = sleep_until_opt(deadline) => {
            if let Err(err) = cancel_client.cancel_command(invocation_id).await {
                write_line_tolerant(stderr, &format!("Warning: could not confirm cancellation: {}", redact(err.message())));
            }
            return emit_interrupted(invocation_id, command_id, "MPT_COMMAND_TIMEOUT", "Command timed out.", 1, json_mode, stdout, stderr);
        }
        res = client.execute_command(invocation_id, command_id, args) => res,
    };

    match outcome {
        Ok(resp) => {
            if json_mode {
                let obj = command_response_json(command_id, &resp);
                write_line_tolerant(stdout, &obj.to_string());
            } else {
                write_line_tolerant(
                    stdout,
                    &format_command_outcome(&resp.state, &resp.summary, &resp.error_message),
                );
            }
            if resp.state == "succeeded" { 0 } else { 1 }
        }
        Err(status) => {
            write_line_tolerant(
                stderr,
                &format!("Command failed: {}", redact(status.message())),
            );
            1
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_streaming<W: Write + ?Sized, E: Write + ?Sized>(
    client: &mut HostControlClient,
    invocation_id: &str,
    command_id: &str,
    args: &Value,
    timeout: Option<Duration>,
    json_mode: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let mut stream = match client
        .execute_command_stream(invocation_id, command_id, args)
        .await
    {
        Ok(s) => s,
        Err(status) => {
            write_line_tolerant(stderr, &format!("Command stream failed: {}", status.message()));
            return 1;
        }
    };

    let mut cancel_client = client.clone();
    let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
    let mut final_state = String::new();
    let mut saw_terminal = false;

    loop {
        let next = tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                if let Err(err) = cancel_client.cancel_command(invocation_id).await {
                    write_line_tolerant(stderr, &format!("Warning: could not confirm cancellation: {}", redact(err.message())));
                }
                return emit_interrupted(invocation_id, command_id, "MPT_COMMAND_CANCELLED", "Command cancelled by Ctrl+C.", 130, json_mode, stdout, stderr);
            }
            _ = sleep_until_opt(deadline) => {
                if let Err(err) = cancel_client.cancel_command(invocation_id).await {
                    write_line_tolerant(stderr, &format!("Warning: could not confirm cancellation: {}", redact(err.message())));
                }
                return emit_interrupted(invocation_id, command_id, "MPT_COMMAND_TIMEOUT", "Command timed out.", 1, json_mode, stdout, stderr);
            }
            msg = stream.message() => msg,
        };

        match next {
            Ok(Some(evt)) => {
                final_state = resolve_stream_event_state(&evt).to_owned();
                if json_mode {
                    let line = command_event_json(&evt);
                    write_line_tolerant(stdout, &line.to_string());
                } else if evt.terminal {
                    if let Some(resp) = evt.final_response {
                        write_line_tolerant(
                            stdout,
                            &format_command_outcome(
                                &resp.state,
                                &resp.summary,
                                &resp.error_message,
                            ),
                        );
                    } else if !evt.message.is_empty() {
                        write_line_tolerant(stdout, &format!("{}: {}", evt.state, evt.message));
                    }
                } else if !evt.message.is_empty() {
                    write_line_tolerant(stdout, &evt.message);
                }
                if evt.terminal {
                    saw_terminal = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(status) => {
                write_line_tolerant(
                    stderr,
                    &format!("Command stream error: {}", redact(status.message())),
                );
                return 1;
            }
        }
    }

    if !saw_terminal {
        write_line_tolerant(
            stderr,
            "Command stream ended before a terminal result was received.",
        );
        return 1;
    }

    if final_state == "succeeded" { 0 } else { 1 }
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(ts) => tokio::time::sleep_until(ts).await,
        None => std::future::pending::<()>().await,
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_interrupted<W: Write + ?Sized, E: Write + ?Sized>(
    invocation_id: &str,
    command_id: &str,
    code: &str,
    message: &str,
    exit_code: i32,
    json_mode: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    write_line_tolerant(stderr, message);
    if json_mode {
        let obj = json!({
            "invocationId": invocation_id,
            "commandId": command_id,
            "state": if code == "MPT_COMMAND_CANCELLED" { "cancelled" } else { "failed" },
            "errorCode": code,
            "errorMessage": message,
        });
        write_line_tolerant(stdout, &obj.to_string());
    }
    exit_code
}

#[allow(clippy::too_many_arguments)]
async fn run_external_stdio_tool<W: Write + ?Sized, E: Write + ?Sized>(
    tool_path: &Path,
    invocation_id: &str,
    command_id: &str,
    args: &Value,
    allow_exec: bool,
    timeout_opt: Option<&str>,
    json_mode: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let abs = make_absolute_lossy(tool_path);
    let (tool_dir, manifest_path) = if abs.is_dir() {
        (abs.clone(), abs.join("tool.json"))
    } else {
        (
            abs.parent().map(Path::to_path_buf).unwrap_or_default(),
            abs,
        )
    };
    let manifest = match read_tool_manifest_file(&manifest_path) {
        Ok(Some((m, _))) => m,
        Ok(None) => {
            write_line_tolerant(stderr, "Manifest carries no tool definition.");
            return 1;
        }
        Err(err) => {
            write_line_tolerant(stderr, &err);
            return 1;
        }
    };
    let Some(runtime) = manifest.runtime.as_ref() else {
        write_line_tolerant(stderr, "Tool manifest does not declare a runtime block.");
        return 2;
    };

    let mut policy = match StdioExecutionPolicy::from_runtime(allow_exec, runtime) {
        Ok(p) => p,
        Err(err) => {
            write_line_tolerant(stderr, &err.to_string());
            return 2;
        }
    };
    if let Some(raw_timeout) = timeout_opt {
        match parse_optional_timeout(Some(raw_timeout)) {
            Ok(Some(dur)) => {
                policy.timeout = dur;
                if let Err(err) = policy.validate() {
                    write_line_tolerant(stderr, &err.to_string());
                    return 2;
                }
            }
            Ok(None) => {}
            Err(msg) => {
                write_line_tolerant(stderr, &msg);
                return 2;
            }
        }
    }

    match execute_stdio_command(&tool_dir, runtime, invocation_id, command_id, args, &policy).await {
        Ok(result) => {
            if json_mode {
                if let Ok(text) = serde_json::to_string(&result) {
                    write_line_tolerant(stdout, &text);
                }
            } else {
                write_line_tolerant(
                    stdout,
                    &format_command_outcome(
                        &result.state,
                        &result.output,
                        result.error_message.as_deref().unwrap_or(""),
                    ),
                );
            }
            if result.success { 0 } else { 1 }
        }
        Err(err) => {
            let code = if matches!(err, crate::stdio_jsonrpc::StdioError::OptInRequired) {
                2
            } else {
                1
            };
            write_line_tolerant(stderr, &format!("{}: {err}", err.code()));
            if json_mode {
                let obj = json!({
                    "invocationId": invocation_id,
                    "commandId": command_id,
                    "state": "failed",
                    "errorCode": err.code(),
                    "errorMessage": err.to_string(),
                });
                write_line_tolerant(stdout, &obj.to_string());
            }
            code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_command_args_object_and_rejects_non_object() {
        let ok = parse_command_args(&["demo".to_owned(), "--args".to_owned(), r#"{"a":1}"#.to_owned()]).unwrap();
        assert_eq!(ok["a"], 1);
        assert!(parse_command_args(&["demo".to_owned(), "--args".to_owned(), "[1,2]".to_owned()]).is_err());
        assert!(parse_optional_timeout(Some("0")).is_err());
        assert!(parse_optional_timeout(Some("5")).unwrap().is_some());
    }

    #[test]
    fn deduplicates_error_outcome_and_prefers_final_response_state() {
        assert_eq!(
            format_command_outcome("failed", "boom", "boom"),
            "failed: boom"
        );
        assert_eq!(
            format_command_outcome("failed", "context", "boom"),
            "failed: context (boom)"
        );
        assert_eq!(format_command_outcome("succeeded", "ok", ""), "succeeded: ok");

        let evt = host::CommandExecutionEvent {
            invocation_id: "inv-1".to_owned(),
            command_id: "demo.fail".to_owned(),
            state: "running".to_owned(),
            sequence: 2,
            terminal: true,
            final_response: Some(host::CommandExecutionResponse {
                invocation_id: "inv-1".to_owned(),
                state: "failed".to_owned(),
                summary: "boom".to_owned(),
                error_code: "MPT_COMMAND_FAILED".to_owned(),
                error_message: "boom".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(resolve_stream_event_state(&evt), "failed");
        let val = command_event_json(&evt);
        assert_eq!(val["terminal"], true);
        assert_eq!(val["finalResponse"]["errorCode"], "MPT_COMMAND_FAILED");
    }

    #[tokio::test]
    async fn rejects_unsafe_invocation_id_before_connecting() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_command(
            &[
                "demo.cmd".to_owned(),
                "--invocation-id".to_owned(),
                "../escape".to_owned(),
            ],
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 2);
        assert!(!err.is_empty());
    }
}
