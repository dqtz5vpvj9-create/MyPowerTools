//! Faithful Rust port of `src/MyPowerTools.Cli/TransferCli.cs`.
//!
//! Preserves exact option whitelists, validation rules, exit codes, JSON
//! envelope structure, secret-file error suppression, `invite` `0o600` creation,
//! subscribe-before-inspect receipt waiting, and Quark cloud-only gating.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::invoker::{CancelSignal, InvokerError, TransferInvoker};

const SECRET_ERROR_MESSAGE: &str =
    "The secret-file operation failed. Check the file and Runner diagnostics.";
const MAX_TIMEOUT_SECONDS: f64 = (u32::MAX - 1) as f64 / 1000.0;

const ALLOWED_OPTIONS: &[&str] = &[
    "--json",
    "--wait",
    "--endpoint-address",
    "--data-root",
    "--to",
    "--conversation",
    "--text",
    "--file",
    "--receipt-from",
    "--via",
    "--timeout",
    "--item",
    "--from",
    "--code-file",
    "--provider",
    "--operation",
    "--credential-file",
    "--kind",
    "--account",
    "--mode",
    "--output",
    "--ttl",
    "--max-downloads",
    "--id",
];

/// Captured result of running a single transfer CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

enum CliError {
    InvalidArgument(String),
    CommandFailed(String),
    AcceptedSendWait { send_result: Value, message: String },
    Cancelled,
}

impl CliError {
    fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidArgument(msg.into())
    }

    fn failed(msg: impl Into<String>) -> Self {
        Self::CommandFailed(msg.into())
    }

    fn from_invoker(err: InvokerError) -> Self {
        match err {
            InvokerError::Cancelled => Self::Cancelled,
            InvokerError::Timeout(msg)
            | InvokerError::Command(msg)
            | InvokerError::Transport(msg) => Self::CommandFailed(msg),
        }
    }

    fn message(&self) -> String {
        match self {
            Self::InvalidArgument(msg) | Self::CommandFailed(msg) => msg.clone(),
            Self::AcceptedSendWait { message, .. } => format!(
                "The send was accepted, but receipt waiting failed. Query the returned item IDs instead of sending again. {message}"
            ),
            Self::Cancelled => "Operation was cancelled.".to_owned(),
        }
    }
}

/// Runs a transfer CLI command against `invoker`, returning its JSON envelope
/// line and exact exit code (`0` ok, `1` failure, `2` invalid arguments, `3` receipt timeout).
pub async fn run_with_invoker(
    args: &[String],
    invoker: &dyn TransferInvoker,
    cancel: CancelSignal,
) -> Result<CliOutcome, InvokerError> {
    let raw_command = args.first().map(String::as_str).unwrap_or("help");
    let command = if matches!(raw_command, "-h" | "--help") {
        "help"
    } else {
        raw_command
    };

    let result = execute_top(command, &args[1..], invoker, &cancel).await;
    match result {
        Ok((data, code, is_help)) => {
            let envelope = if is_help {
                json!({
                    "ok": true,
                    "command": "help",
                    "data": data,
                })
            } else {
                json!({
                    "ok": code == 0,
                    "command": command,
                    "data": data,
                    "error": if code == 0 {
                        Value::Null
                    } else {
                        build_failure_error(command, code)
                    },
                })
            };
            Ok(CliOutcome {
                exit_code: code,
                stdout: format!("{envelope}\n"),
                stderr: String::new(),
            })
        }
        Err(CliError::Cancelled) => Err(InvokerError::Cancelled),
        Err(err) => {
            if cancel.is_cancelled() {
                return Err(InvokerError::Cancelled);
            }
            let is_secret = matches!(command, "pair" | "join" | "invite")
                || (command == "cloud" && args.iter().any(|a| a == "complete"));
            let message = if is_secret {
                SECRET_ERROR_MESSAGE.to_owned()
            } else {
                err.message()
            };
            let (error_code, data, exit_code) = match err {
                CliError::AcceptedSendWait { send_result, .. } => {
                    ("receipt_wait_failed", send_result, 1)
                }
                CliError::InvalidArgument(_) => ("invalid_arguments", Value::Null, 2),
                CliError::CommandFailed(_) => ("command_failed", Value::Null, 1),
                CliError::Cancelled => unreachable!(),
            };
            let envelope = json!({
                "ok": false,
                "command": command,
                "data": data,
                "error": {
                    "code": error_code,
                    "message": message,
                }
            });
            Ok(CliOutcome {
                exit_code,
                stdout: format!("{envelope}\n"),
                stderr: format!("{message}\n"),
            })
        }
    }
}

/// Evaluates whether every requested `item_id` has a saved receipt from its
/// target receiver (`receiver`, or each item's `targetDeviceId`).
///
/// Mirrors `TransferCli.Evaluate`: queued/stored states and receipts from other
/// devices do not confirm delivery. Terminal states (`failed`, `cancelled`,
/// `missing`) produce exit code `1` rather than timeout exit code `3`.
pub fn evaluate_receipts(
    snapshot: &Value,
    ids: &[String],
    receiver: Option<&str>,
    timed_out: bool,
) -> Result<(Value, i32), String> {
    let snapshot_items = snapshot.get("items").and_then(Value::as_array);
    let mut out_items = Vec::with_capacity(ids.len());
    let mut all_confirmed = true;
    let mut any_failed = false;

    for id in ids {
        let item = snapshot_items.and_then(|arr| {
            arr.iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id.as_str()))
        });
        let actual_receiver = receiver
            .or_else(|| item.and_then(|e| e.get("targetDeviceId")).and_then(Value::as_str))
            .ok_or_else(|| {
                "Shared items require --from DEVICE_ID to identify the requested receiver."
                    .to_owned()
            })?;

        let state = item
            .and_then(|e| e.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("missing");
        let receipts_val = item
            .and_then(|e| e.get("receipts"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let confirmed = receipts_val.iter().any(|receipt| {
            receipt.get("deviceId").and_then(Value::as_str) == Some(actual_receiver)
                && receipt.get("itemId").and_then(Value::as_str) == Some(id.as_str())
                && receipt.get("savedAt").is_some_and(|v| !v.is_null())
        });

        all_confirmed &= confirmed;
        any_failed |= !confirmed && matches!(state, "failed" | "cancelled" | "missing");

        out_items.push(json!({
            "itemId": id,
            "state": state,
            "receiverDeviceId": actual_receiver,
            "confirmed": confirmed,
            "receipts": Value::Array(receipts_val),
            "error": item.and_then(|e| e.get("error")).cloned().unwrap_or(Value::Null),
        }));
    }

    let exit_code = if all_confirmed {
        0
    } else if any_failed {
        1
    } else if timed_out {
        3
    } else {
        0
    };

    let summary = json!({
        "items": out_items,
        "confirmed": all_confirmed,
        "timedOut": timed_out && !all_confirmed && !any_failed,
    });
    Ok((summary, exit_code))
}

async fn execute_top(
    command: &str,
    rest: &[String],
    invoker: &dyn TransferInvoker,
    cancel: &CancelSignal,
) -> Result<(Value, i32, bool), CliError> {
    let options = Options::parse(rest)?;
    if command == "help" {
        return Ok((help_payload(), 0, true));
    }

    if !matches!(command, "cloud" | "public" | "drop") && !options.positional.is_empty() {
        return Err(CliError::invalid(format!(
            "Unexpected positional argument: {}",
            options.positional[0]
        )));
    }

    let (data, code) = execute_command(command, &options, invoker, cancel).await?;
    Ok((data, code, false))
}

fn help_payload() -> Value {
    json!({
        "usage": "mpt transfer COMMAND [OPTIONS]",
        "commands": [
            "status",
            "devices",
            "conversations",
            "send",
            "receipts",
            "wait",
            "cancel",
            "pair",
            "join",
            "invite",
            "public",
            "cloud",
            "drop"
        ],
        "send": "send (--to DEVICE_ID | --conversation shared) [--text TEXT] [--file PATH ...] [--via auto|quark] [--wait --receipt-from DEVICE_ID --timeout SECONDS]",
        "receipts": "receipts|wait --item ITEM_ID ... [--from DEVICE_ID] [--timeout SECONDS]",
        "pair": "pair --code-file PATH (device pairing invitation)",
        "join": "join --code-file PATH (private shared conversation invitation)",
        "public": "public status|join|leave|private (server-authorized public room; no invitation needed)",
        "invite": "invite --output PATH (writes a private shared invitation file; PATH must not exist)",
        "cloud": "cloud accounts | authorize --provider quark|baidu | complete --operation ID --credential-file PATH --kind cookie|refreshToken | default --account ID | preferences --mode auto|cloud-only|public-relay",
        "drop": "drop create --file PATH [--ttl SECONDS] [--max-downloads N] | list | revoke --id DROP_ID",
        "common": "--json --endpoint-address ADDRESS --data-root ROOT; environment defaults: MPT_ENDPOINT_ADDRESS, MPT_DATA_ROOT"
    })
}

fn build_failure_error(command: &str, code: i32) -> Value {
    if code == 3 {
        json!({
            "code": "receipt_timeout",
            "message": "Receiver receipts are still pending; queued items remain durable."
        })
    } else if command == "cancel" {
        json!({
            "code": "cancellation_refused",
            "message": "The item could not be cancelled. It may already have been saved by a receiver, or may not exist."
        })
    } else if command == "drop" {
        json!({
            "code": "drop_not_found",
            "message": "The drop link could not be revoked. It may have already expired or does not exist."
        })
    } else {
        json!({
            "code": "delivery_failed",
            "message": "An item failed, was cancelled, or could not be found."
        })
    }
}

async fn call_module(
    invoker: &dyn TransferInvoker,
    name: &str,
    args: Value,
    cancel: &CancelSignal,
) -> Result<Value, CliError> {
    let command = format!("file-transfer.{name}");
    invoker
        .invoke(&command, args, cancel.clone())
        .await
        .map_err(CliError::from_invoker)
}

async fn execute_command(
    command: &str,
    o: &Options,
    invoker: &dyn TransferInvoker,
    cancel: &CancelSignal,
) -> Result<(Value, i32), CliError> {
    match command {
        "status" => Ok((call_module(invoker, "assistant.inspect", json!({}), cancel).await?, 0)),
        "devices" => Ok((call_module(invoker, "assistant.devices", json!({}), cancel).await?, 0)),
        "conversations" => {
            let inspect = call_module(invoker, "assistant.inspect", json!({}), cancel).await?;
            let devices = call_module(invoker, "assistant.devices", json!({}), cancel).await?;
            Ok((
                json!({
                    "shared": inspect.get("identity").cloned().unwrap_or(Value::Null),
                    "devices": devices.get("devices").cloned().unwrap_or(Value::Null),
                }),
                0,
            ))
        }
        "send" => execute_send(o, invoker, cancel).await,
        "receipts" | "wait" => {
            let item_ids = o.many("--item");
            if item_ids.is_empty() {
                return Err(CliError::invalid("Provide at least one --item ITEM_ID."));
            }
            let receipt_from = match o.one("--from")? {
                Some(device) => Some(resolve_device(invoker, device, true, cancel).await?),
                None => None,
            };
            if command == "wait" {
                let timeout = o.timeout()?;
                wait_for_receipts(invoker, &item_ids, receipt_from.as_deref(), timeout, cancel)
                    .await
            } else {
                let snapshot = call_module(invoker, "assistant.inspect", json!({}), cancel).await?;
                evaluate_receipts(&snapshot, &item_ids, receipt_from.as_deref(), false)
                    .map_err(CliError::invalid)
            }
        }
        "cancel" => {
            let item_id = o.required("--item")?;
            let cancellation = call_module(
                invoker,
                "assistant.cancel",
                json!({ "itemId": item_id }),
                cancel,
            )
            .await?;
            let cancelled = cancellation
                .get("cancelled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok((cancellation, if cancelled { 0 } else { 1 }))
        }
        "pair" => {
            let code_file = o.required("--code-file")?;
            let code_text = tokio::fs::read_to_string(code_file)
                .await
                .map_err(|err| CliError::failed(err.to_string()))?;
            let res = call_module(
                invoker,
                "pair.import",
                json!({ "code": code_text.trim() }),
                cancel,
            )
            .await?;
            Ok((res, 0))
        }
        "invite" => execute_invite(o, invoker, cancel).await,
        "join" => {
            let code_file = o.required("--code-file")?;
            let code_text = tokio::fs::read_to_string(code_file)
                .await
                .map_err(|err| CliError::failed(err.to_string()))?;
            let res = call_module(
                invoker,
                "assistant.link.import",
                json!({ "code": code_text.trim() }),
                cancel,
            )
            .await?;
            Ok((res, 0))
        }
        "public" => {
            let action = match o.positional.as_slice() {
                [] => "status",
                [single] => single.as_str(),
                _ => return Err(CliError::invalid("public status|join|leave|private")),
            };
            if action == "status" {
                return Ok((
                    call_module(invoker, "assistant.inspect", json!({}), cancel).await?,
                    0,
                ));
            }
            if !matches!(action, "join" | "leave" | "private") {
                return Err(CliError::invalid("public status|join|leave|private"));
            }
            let changed = call_module(
                invoker,
                &format!("assistant.public.{action}"),
                json!({}),
                cancel,
            )
            .await?;
            let inspect = call_module(invoker, "assistant.inspect", json!({}), cancel).await?;
            Ok((
                json!({
                    "result": changed,
                    "identity": inspect.get("identity").cloned().unwrap_or(Value::Null),
                }),
                0,
            ))
        }
        "cloud" => execute_cloud(o, invoker, cancel).await,
        "drop" => execute_drop(o, invoker, cancel).await,
        _ => Err(CliError::invalid(
            "Commands: status, devices, conversations, send, receipts, wait, cancel, pair, join, invite, public status|join|leave|private, cloud accounts|authorize|complete|default|preferences, drop create|list|revoke. All output is JSON; use --json for explicit machine mode.",
        )),
    }
}

async fn execute_send(
    o: &Options,
    invoker: &dyn TransferInvoker,
    cancel: &CancelSignal,
) -> Result<(Value, i32), CliError> {
    let to = o.one("--to")?;
    let conversation = o.one("--conversation")?;
    if to.is_some() == conversation.is_some()
        || conversation.is_some_and(|c| c != "shared")
    {
        return Err(CliError::invalid(
            "Choose exactly one of --to DEVICE_ID or --conversation shared.",
        ));
    }

    let via = o.one("--via")?.unwrap_or("auto");
    if !matches!(via, "auto" | "quark") {
        return Err(CliError::invalid("--via must be auto or quark."));
    }

    if to.is_some() && via == "quark" {
        return Err(CliError::invalid(
            "Quark attachments support shared conversations only; private sends cannot use Quark.",
        ));
    }

    let receipt_from_opt = o.one("--receipt-from")?;
    if to.is_some() && receipt_from_opt.is_some() {
        return Err(CliError::invalid(
            "Private sends use the target device's receipts; --receipt-from is for shared sends.",
        ));
    }

    let wait = o.flag("--wait");
    if wait && to.is_none() && receipt_from_opt.is_none() {
        return Err(CliError::invalid(
            "Shared --wait requires --receipt-from DEVICE_ID.",
        ));
    }

    let wait_timeout = if wait { o.timeout()? } else { 120.0 };
    let text = o.one("--text")?;
    let raw_files = o.many("--file");
    let mut paths = Vec::with_capacity(raw_files.len());
    for raw in raw_files {
        paths.push(resolve_full_path(&raw)?);
    }

    if text.is_none_or(str::is_empty) && paths.is_empty() {
        return Err(CliError::invalid("Provide --text or at least one --file."));
    }

    for path in &paths {
        if !path.is_file() {
            return Err(CliError::invalid(format!(
                "File does not exist: {}",
                path.display()
            )));
        }
    }

    let target = match to {
        Some(target_name) => Some(resolve_device(invoker, target_name, false, cancel).await?),
        None => None,
    };
    let receiver = match &target {
        Some(id) => Some(id.clone()),
        None => match receipt_from_opt {
            Some(from) => Some(resolve_device(invoker, from, true, cancel).await?),
            None => None,
        },
    };

    if via == "quark" {
        let cloud = call_module(invoker, "cloud.accounts.inspect", json!({}), cancel).await?;
        let selected = cloud
            .get("preferences")
            .and_then(|p| p.get("defaultAccountId"))
            .and_then(Value::as_str);
        let mode = cloud
            .get("preferences")
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str);
        let has_ready_quark = cloud
            .get("accounts")
            .and_then(Value::as_array)
            .is_some_and(|accounts| {
                accounts.iter().any(|account| {
                    account.get("id").and_then(Value::as_str) == selected
                        && selected.is_some()
                        && account.get("providerId").and_then(Value::as_str) == Some("quark")
                        && account.get("status").and_then(Value::as_str) == Some("ready")
                })
            });

        if mode != Some("cloudOnly") || !has_ready_quark {
            return Err(CliError::invalid(
                "Quark requires a ready Quark default account and cloud-only mode. Use transfer cloud default --account ID and transfer cloud preferences --mode cloud-only explicitly.",
            ));
        }
        // `transferAvailable` is learned by the first backend publish; it must not gate enqueue.
    }

    let path_values: Vec<Value> = paths
        .iter()
        .map(|p| Value::String(p.to_string_lossy().into_owned()))
        .collect();
    let mut send_args = Map::new();
    if let Some(t) = text.filter(|s| !s.is_empty()) {
        send_args.insert("text".to_owned(), Value::String(t.to_owned()));
    }
    send_args.insert("paths".to_owned(), Value::Array(path_values));

    if let Some(target_id) = target {
        send_args.insert("targetDeviceId".to_owned(), Value::String(target_id));
    } else {
        let inspect = call_module(invoker, "assistant.inspect", json!({}), cancel).await?;
        if let Some(conv_key) = inspect
            .get("identity")
            .and_then(|i| i.get("conversationKey"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            send_args.insert("conversationKey".to_owned(), Value::String(conv_key.to_owned()));
        }
    }

    let mut sent = call_module(invoker, "assistant.send", Value::Object(send_args), cancel).await?;
    if !wait {
        return Ok((sent, 0));
    }

    let ids: Vec<String> = sent
        .get("itemIds")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::AcceptedSendWait {
            send_result: sent.clone(),
            message: "Runner returned no itemIds array.".to_owned(),
        })?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();

    match wait_for_receipts(invoker, &ids, receiver.as_deref(), wait_timeout, cancel).await {
        Ok((delivery, code)) => {
            if let Some(obj) = sent.as_object_mut() {
                obj.insert("delivery".to_owned(), delivery);
            }
            Ok((sent, code))
        }
        Err(CliError::Cancelled) => Err(CliError::Cancelled),
        Err(err) => Err(CliError::AcceptedSendWait {
            send_result: sent,
            message: err.message(),
        }),
    }
}

async fn execute_invite(
    o: &Options,
    invoker: &dyn TransferInvoker,
    cancel: &CancelSignal,
) -> Result<(Value, i32), CliError> {
    let invitation_path = resolve_full_path(o.required("--output")?)?;
    let invitation = call_module(invoker, "assistant.link.export", json!({}), cancel).await?;
    let code = invitation
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CliError::failed("Runner returned no shared invitation."))?;

    write_secret_file_new(&invitation_path, code).map_err(|err| CliError::failed(err.to_string()))?;

    let mut result = Map::new();
    result.insert(
        "filename".to_owned(),
        Value::String(invitation_path.to_string_lossy().into_owned()),
    );
    for field in ["name", "address", "relayIncluded", "linked", "linkState"] {
        if let Some(val) = invitation.get(field) {
            result.insert(field.to_owned(), val.clone());
        }
    }
    Ok((Value::Object(result), 0))
}

fn write_secret_file_new(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts.open(path)?;
    file.write_all(contents.as_bytes())?;
    file.flush()
}

async fn execute_cloud(
    o: &Options,
    invoker: &dyn TransferInvoker,
    cancel: &CancelSignal,
) -> Result<(Value, i32), CliError> {
    let action = match o.positional.as_slice() {
        [single] => single.as_str(),
        _ => {
            return Err(CliError::invalid(
                "Choose cloud accounts, authorize, complete, default, or preferences.",
            ));
        }
    };
    match action {
        "accounts" => Ok((
            call_module(invoker, "cloud.accounts.inspect", json!({}), cancel).await?,
            0,
        )),
        "default" => {
            let account_id = o.required("--account")?;
            let res = call_module(
                invoker,
                "cloud.accounts.default",
                json!({ "accountId": account_id }),
                cancel,
            )
            .await?;
            Ok((res, 0))
        }
        "preferences" => {
            let mode = o.required("--mode")?;
            let wire_mode = match mode {
                "auto" => "auto",
                "cloud-only" => "cloudOnly",
                "public-relay" => "publicRelay",
                _ => {
                    return Err(CliError::invalid(
                        "--mode must be auto, cloud-only or public-relay.",
                    ));
                }
            };
            let res = call_module(
                invoker,
                "cloud.accounts.preferences",
                json!({ "mode": wire_mode }),
                cancel,
            )
            .await?;
            Ok((res, 0))
        }
        "authorize" => {
            let provider = o.required("--provider")?;
            if !matches!(provider, "quark" | "baidu") {
                return Err(CliError::invalid("--provider must be quark or baidu."));
            }
            let res = call_module(
                invoker,
                "cloud.accounts.authorize.begin",
                json!({
                    "providerId": provider,
                    "nativeAuthorizationAvailable": true,
                }),
                cancel,
            )
            .await?;
            Ok((res, 0))
        }
        "complete" => {
            let kind = o.required("--kind")?;
            if !matches!(kind, "cookie" | "refreshToken") {
                return Err(CliError::invalid("--kind must be cookie or refreshToken."));
            }
            let operation_id = o.required("--operation")?;
            let cred_file = o.required("--credential-file")?;
            let credential = tokio::fs::read_to_string(cred_file)
                .await
                .map_err(|err| CliError::failed(err.to_string()))?;
            let res = call_module(
                invoker,
                "cloud.accounts.authorize.complete",
                json!({
                    "operationId": operation_id,
                    "credentialKind": kind,
                    "credential": credential.trim(),
                }),
                cancel,
            )
            .await?;
            Ok((res, 0))
        }
        _ => Err(CliError::invalid(
            "Choose cloud accounts, authorize, complete, default, or preferences.",
        )),
    }
}

async fn execute_drop(
    o: &Options,
    invoker: &dyn TransferInvoker,
    cancel: &CancelSignal,
) -> Result<(Value, i32), CliError> {
    let action = match o.positional.as_slice() {
        [single] => single.as_str(),
        _ => return Err(CliError::invalid("Choose drop create, list, or revoke.")),
    };
    match action {
        "create" => {
            let full_path = resolve_full_path(o.required("--file")?)?;
            if !full_path.is_file() {
                return Err(CliError::invalid(format!(
                    "File does not exist: {}",
                    full_path.display()
                )));
            }
            let mut args = Map::new();
            args.insert(
                "path".to_owned(),
                Value::String(full_path.to_string_lossy().into_owned()),
            );
            if let Some(raw_ttl) = o.one("--ttl")? {
                let ttl = raw_ttl
                    .parse::<i32>()
                    .ok()
                    .filter(|v| (60..=86400).contains(v))
                    .ok_or_else(|| {
                        CliError::invalid(
                            "--ttl must be an integer between 60 and 86400 seconds.",
                        )
                    })?;
                args.insert("ttlSeconds".to_owned(), json!(ttl));
            }
            if let Some(raw_max) = o.one("--max-downloads")? {
                let max_dl = raw_max
                    .parse::<i32>()
                    .ok()
                    .filter(|v| *v >= 0)
                    .ok_or_else(|| {
                        CliError::invalid(
                            "--max-downloads must be 0 (unlimited) or a positive integer.",
                        )
                    })?;
                args.insert("maxDownloads".to_owned(), json!(max_dl));
            }
            let res = call_module(invoker, "drop.create", Value::Object(args), cancel).await?;
            Ok((res, 0))
        }
        "list" => Ok((call_module(invoker, "drop.list", json!({}), cancel).await?, 0)),
        "revoke" => {
            let drop_id = o.required("--id")?;
            let response = call_module(
                invoker,
                "drop.revoke",
                json!({ "id": drop_id }),
                cancel,
            )
            .await?;
            let revoked = response
                .get("revoked")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok((response, if revoked { 0 } else { 1 }))
        }
        _ => Err(CliError::invalid("Choose drop create, list, or revoke.")),
    }
}

async fn resolve_device(
    invoker: &dyn TransferInvoker,
    value: &str,
    receipt_filter: bool,
    cancel: &CancelSignal,
) -> Result<String, CliError> {
    let response = call_module(invoker, "assistant.devices", json!({}), cancel).await?;
    let devices = response
        .get("devices")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::failed("Runner returned no devices array."))?;

    if devices
        .iter()
        .any(|d| d.get("deviceId").and_then(Value::as_str) == Some(value))
    {
        return Ok(value.to_owned());
    }

    let matches: Vec<&Value> = devices
        .iter()
        .filter(|d| d.get("name").and_then(Value::as_str) == Some(value))
        .collect();

    // Public-room receipts do not require private pairing or a contact-list entry.
    if receipt_filter && matches.is_empty() {
        return Ok(value.to_owned());
    }

    match matches.as_slice() {
        [single] => single
            .get("deviceId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| CliError::failed("Matched device entry has no deviceId.")),
        [] => Err(CliError::invalid(format!("Unknown device: {value}"))),
        _ => Err(CliError::invalid(format!(
            "Ambiguous device name; use a device ID: {value}"
        ))),
    }
}

async fn wait_for_receipts(
    invoker: &dyn TransferInvoker,
    ids: &[String],
    receiver: Option<&str>,
    timeout_seconds: f64,
    caller_cancel: &CancelSignal,
) -> Result<(Value, i32), CliError> {
    let deadline = caller_cancel.child();
    let timer = CancelSignal::with_timeout(Duration::from_secs_f64(timeout_seconds));
    let linked = link_cancel(&deadline, &timer);
    let _cleanup = CancelGuard(linked.clone());

    // Subscribe before inspecting from sequence 0 to close the subscribe/read race.
    let mut subscription = match invoker.subscribe_events(linked.clone()).await {
        Ok(sub) => sub,
        Err(InvokerError::Cancelled) if caller_cancel.is_cancelled() => {
            return Err(CliError::Cancelled);
        }
        Err(InvokerError::Cancelled | InvokerError::Timeout(_)) => {
            return Err(CliError::failed(
                "Receipt inspection timed out; queued items remain durable.",
            ));
        }
        Err(err) => return Err(CliError::from_invoker(err)),
    };

    let mut last: Option<Value> = None;
    loop {
        let snapshot = match call_module(invoker, "assistant.inspect", json!({}), &linked).await {
            Ok(snap) => snap,
            Err(CliError::Cancelled) if caller_cancel.is_cancelled() => {
                return Err(CliError::Cancelled);
            }
            Err(CliError::Cancelled) => {
                return match last {
                    Some(prev) => evaluate_receipts(&prev, ids, receiver, true)
                        .map_err(CliError::invalid),
                    None => Err(CliError::failed(
                        "Receipt inspection timed out; queued items remain durable.",
                    )),
                };
            }
            Err(err) => return Err(err),
        };

        let result = evaluate_receipts(&snapshot, ids, receiver, false)
            .map_err(CliError::invalid)?;
        let confirmed = result
            .0
            .get("confirmed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if confirmed || result.1 != 0 {
            return Ok(result);
        }
        last = Some(snapshot);

        match subscription.next_event(linked.clone()).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(CliError::failed(
                    "Runner event stream closed while waiting for receiver receipts.",
                ));
            }
            Err(InvokerError::Cancelled) if caller_cancel.is_cancelled() => {
                return Err(CliError::Cancelled);
            }
            Err(InvokerError::Cancelled | InvokerError::Timeout(_)) => {
                return match last {
                    Some(prev) => evaluate_receipts(&prev, ids, receiver, true)
                        .map_err(CliError::invalid),
                    None => Err(CliError::failed(
                        "Receipt inspection timed out; queued items remain durable.",
                    )),
                };
            }
            Err(err) => return Err(CliError::from_invoker(err)),
        }
    }
}

fn link_cancel(a: &CancelSignal, b: &CancelSignal) -> CancelSignal {
    let out = CancelSignal::new();
    if a.is_cancelled() || b.is_cancelled() {
        out.cancel();
        return out;
    }
    let a = a.clone();
    let b = b.clone();
    let o = out.clone();
    tokio::spawn(async move {
        tokio::select! {
            () = a.cancelled() => o.cancel(),
            () = b.cancelled() => o.cancel(),
            () = o.cancelled() => {}
        }
    });
    out
}

struct CancelGuard(CancelSignal);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn resolve_full_path(raw: &str) -> Result<PathBuf, CliError> {
    std::path::absolute(raw)
        .map_err(|err| CliError::invalid(format!("Invalid path '{raw}': {err}")))
}

struct Options {
    values: HashMap<String, Vec<String>>,
    positional: Vec<String>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, CliError> {
        let mut values: HashMap<String, Vec<String>> = HashMap::new();
        let mut positional = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let key = &args[i];
            if !key.starts_with("--") {
                positional.push(key.clone());
                i += 1;
                continue;
            }
            if !ALLOWED_OPTIONS.contains(&key.as_str()) {
                return Err(CliError::invalid(format!("Unknown option: {key}")));
            }
            let value = if matches!(key.as_str(), "--json" | "--wait") {
                "true".to_owned()
            } else {
                i += 1;
                args.get(i)
                    .cloned()
                    .ok_or_else(|| CliError::invalid(format!("Missing value for {key}")))?
            };
            values.entry(key.clone()).or_default().push(value);
            i += 1;
        }
        Ok(Self { values, positional })
    }

    fn many(&self, key: &str) -> Vec<String> {
        self.values.get(key).cloned().unwrap_or_default()
    }

    fn one(&self, key: &str) -> Result<Option<&str>, CliError> {
        match self.values.get(key).map(Vec::as_slice) {
            None | Some([]) => Ok(None),
            Some([single]) => Ok(Some(single.as_str())),
            Some(_) => Err(CliError::invalid(format!("Option must appear once: {key}"))),
        }
    }

    fn required(&self, key: &str) -> Result<&str, CliError> {
        self.one(key)?
            .ok_or_else(|| CliError::invalid(format!("Missing {key}")))
    }

    fn flag(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    fn timeout(&self) -> Result<f64, CliError> {
        let raw = self.one("--timeout")?.unwrap_or("120");
        let number = raw.parse::<f64>().ok().filter(|n| {
            n.is_finite() && *n > 0.0 && *n <= MAX_TIMEOUT_SECONDS
        });
        number.ok_or_else(|| {
            CliError::invalid(
                "--timeout must be a positive number of seconds no greater than 4294967.294.",
            )
        })
    }
}
