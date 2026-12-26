//! Full-parity port of `TransferCli.cs` (`mpt transfer ...`).
//!
//! All output is a single-line JSON envelope `{ ok, command, data, error }`. Secret-bearing
//! operations (`pair`, `join`, `invite`, `cloud complete`) never leak backend error details.

use crate::args::write_line_tolerant;
use crate::ipc_clients::{HostControlClient, new_invocation_id};
use crate::paths::{make_absolute_lossy, parse_optional_data_root};
use mpt_protocol::host;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::watch;
use tonic::Streaming;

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

/// Boxed future alias used by object-safe transfer traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Subscription yielding a wake-up signal when `file-transfer.assistant.changed` fires.
pub trait TransferEventStream: Send {
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<()>, String>>;
}

/// Command/event abstraction mirroring `ITransferCommandInvoker` in `TransferCli.cs`.
pub trait TransferInvoker: Send + Sync {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, String>>;

    fn events(&self) -> BoxFuture<'_, Result<Box<dyn TransferEventStream>, String>>;
}

/// Live gRPC-backed transfer invoker over `HostControlClient`.
pub struct HostTransferInvoker {
    client: HostControlClient,
}

impl HostTransferInvoker {
    pub fn new(client: HostControlClient) -> Self {
        Self { client }
    }
}

struct HostTransferEventStream {
    stream: Streaming<host::HostEvent>,
}

impl TransferEventStream for HostTransferEventStream {
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<()>, String>> {
        Box::pin(async move {
            loop {
                match self.stream.message().await {
                    Ok(Some(evt)) => {
                        // Ignore command lifecycle events (including our own inspect) to avoid
                        // an inspect/event feedback loop while the receiver is idle.
                        if evt.source_id == "file-transfer"
                            && evt.r#type == "file-transfer.assistant.changed"
                        {
                            return Ok(Some(()));
                        }
                    }
                    Ok(None) => return Ok(None),
                    Err(status) => return Err(status.message().to_owned()),
                }
            }
        })
    }
}

impl TransferInvoker for HostTransferInvoker {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, String>> {
        let mut client = self.client.clone();
        let command_owned = command.to_owned();
        Box::pin(async move {
            let invocation_id = new_invocation_id();
            let resp = client
                .execute_command(&invocation_id, &command_owned, &args)
                .await
                .map_err(|status| status.message().to_owned())?;
            if resp.state != "succeeded" {
                let err = if resp.error_message.is_empty() {
                    resp.summary
                } else {
                    resp.error_message
                };
                return Err(err);
            }
            if resp.summary.trim().is_empty() {
                return Ok(json!({}));
            }
            serde_json::from_str(&resp.summary)
                .map_err(|err| format!("Invalid JSON response from '{command_owned}': {err}"))
        })
    }

    fn events(&self) -> BoxFuture<'_, Result<Box<dyn TransferEventStream>, String>> {
        let mut client = self.client.clone();
        Box::pin(async move {
            let stream = client
                .subscribe_host_events(0)
                .await
                .map_err(|status| status.message().to_owned())?;
            let boxed: Box<dyn TransferEventStream> = Box::new(HostTransferEventStream { stream });
            Ok(boxed)
        })
    }
}

enum TransferError {
    InvalidArgs(String),
    CommandFailed(String),
    AcceptedSendWait { send_result: Value, message: String },
    Cancelled,
}

impl TransferError {
    fn code(&self) -> &'static str {
        match self {
            Self::InvalidArgs(_) => "invalid_arguments",
            Self::CommandFailed(_) => "command_failed",
            Self::AcceptedSendWait { .. } => "receipt_wait_failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn exit_code(&self) -> i32 {
        match self {
            Self::InvalidArgs(_) => 2,
            Self::CommandFailed(_) | Self::AcceptedSendWait { .. } => 1,
            Self::Cancelled => 130,
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::InvalidArgs(m) | Self::CommandFailed(m) => m,
            Self::AcceptedSendWait { message, .. } => message,
            Self::Cancelled => "Receipt wait cancelled.",
        }
    }
}

/// Runs `mpt transfer ...` against the running Runner over local IPC.
pub async fn run_transfer<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = cancel_tx.send(true);
        }
    });
    run_transfer_with_invoker(args, stdout, stderr, None, cancel_rx).await
}

/// Runs `mpt transfer ...` with an optional injected invoker and cancellation signal (for tests).
pub async fn run_transfer_with_invoker<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
    injected: Option<&dyn TransferInvoker>,
    cancel_rx: watch::Receiver<bool>,
) -> i32 {
    let mut command = args.first().map(String::as_str).unwrap_or("help");
    if command == "-h" || command == "--help" {
        command = "help";
    }

    let options = match Options::parse(args.get(1..).unwrap_or(&[])) {
        Ok(o) => o,
        Err(msg) => {
            return emit_error(command, args, &TransferError::InvalidArgs(msg), stdout, stderr);
        }
    };

    if command == "help" {
        write_help(stdout);
        return 0;
    }

    let owned_invoker;
    let invoker: &dyn TransferInvoker = match injected {
        Some(inv) => inv,
        None => {
            let endpoint = match options.one("--endpoint-address") {
                Ok(v) => v,
                Err(msg) => {
                    return emit_error(
                        command,
                        args,
                        &TransferError::InvalidArgs(msg),
                        stdout,
                        stderr,
                    );
                }
            };
            let data_root_opt = match options.one("--data-root") {
                Ok(v) => v,
                Err(msg) => {
                    return emit_error(
                        command,
                        args,
                        &TransferError::InvalidArgs(msg),
                        stdout,
                        stderr,
                    );
                }
            };
            let data_root_path = parse_optional_data_root(data_root_opt);
            match HostControlClient::connect(endpoint, data_root_path.as_deref()).await {
                Ok(client) => {
                    owned_invoker = HostTransferInvoker::new(client);
                    &owned_invoker
                }
                Err(err) => {
                    return emit_error(
                        command,
                        args,
                        &TransferError::CommandFailed(err.to_string()),
                        stdout,
                        stderr,
                    );
                }
            }
        }
    };

    if !matches!(command, "cloud" | "public" | "drop") && !options.positional.is_empty() {
        let msg = format!("Unexpected positional argument: {}", options.positional[0]);
        return emit_error(command, args, &TransferError::InvalidArgs(msg), stdout, stderr);
    }

    match execute_command(command, &options, invoker, cancel_rx).await {
        Ok((data, code)) => {
            let error = if code == 0 {
                Value::Null
            } else {
                build_failure_error(command, code)
            };
            let envelope = json!({
                "ok": code == 0,
                "command": command,
                "data": data,
                "error": error,
            });
            write_line_tolerant(stdout, &envelope.to_string());
            code
        }
        Err(err) => emit_error(command, args, &err, stdout, stderr),
    }
}

fn emit_error<W: Write + ?Sized, E: Write + ?Sized>(
    command: &str,
    args: &[String],
    err: &TransferError,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let is_secret_op = matches!(command, "pair" | "join" | "invite")
        || (command == "cloud" && args.iter().any(|a| a == "complete"));
    let message = if is_secret_op && !matches!(err, TransferError::InvalidArgs(_)) {
        "The secret-file operation failed. Check the file and Runner diagnostics."
    } else {
        err.message()
    };

    write_line_tolerant(stderr, message);
    let data = match err {
        TransferError::AcceptedSendWait { send_result, .. } => send_result.clone(),
        _ => Value::Null,
    };
    let envelope = json!({
        "ok": false,
        "command": command,
        "data": data,
        "error": {
            "code": err.code(),
            "message": message,
        }
    });
    write_line_tolerant(stdout, &envelope.to_string());
    err.exit_code()
}

fn write_help<W: Write + ?Sized>(stdout: &mut W) {
    let help = json!({
        "ok": true,
        "command": "help",
        "data": {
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
            "common": "--json --endpoint-address ADDRESS --data-root ROOT; environment defaults: MPT_HOSTCONTROL_ENDPOINT, MPT_ENDPOINT_ADDRESS, MPT_DATA_ROOT"
        }
    });
    write_line_tolerant(stdout, &help.to_string());
}

fn build_failure_error(command: &str, code: i32) -> Value {
    if code == 3 {
        return json!({
            "code": "receipt_timeout",
            "message": "Receiver receipts are still pending; queued items remain durable."
        });
    }
    if command == "cancel" {
        return json!({
            "code": "cancellation_refused",
            "message": "The item could not be cancelled. It may already have been saved by a receiver, or may not exist."
        });
    }
    if command == "drop" {
        return json!({
            "code": "drop_not_found",
            "message": "The drop link could not be revoked. It may have already expired or does not exist."
        });
    }
    json!({
        "code": "delivery_failed",
        "message": "An item failed, was cancelled, or could not be found."
    })
}

async fn call_module(invoker: &dyn TransferInvoker, name: &str, args: Value) -> Result<Value, TransferError> {
    invoker
        .invoke(&format!("file-transfer.{name}"), args)
        .await
        .map_err(TransferError::CommandFailed)
}

async fn execute_command(
    command: &str,
    o: &Options,
    invoker: &dyn TransferInvoker,
    cancel_rx: watch::Receiver<bool>,
) -> Result<(Value, i32), TransferError> {
    match command {
        "status" => Ok((call_module(invoker, "assistant.inspect", json!({})).await?, 0)),
        "devices" => Ok((call_module(invoker, "assistant.devices", json!({})).await?, 0)),
        "conversations" => {
            let inspect = call_module(invoker, "assistant.inspect", json!({})).await?;
            let devices = call_module(invoker, "assistant.devices", json!({})).await?;
            Ok((
                json!({
                    "shared": inspect.get("identity").cloned().unwrap_or(Value::Null),
                    "devices": devices.get("devices").cloned().unwrap_or(Value::Null),
                }),
                0,
            ))
        }
        "send" => send(o, invoker, cancel_rx).await,
        "receipts" | "wait" => {
            let item_ids = o.many("--item");
            if item_ids.is_empty() {
                return Err(TransferError::InvalidArgs(
                    "Provide at least one --item ITEM_ID.".to_owned(),
                ));
            }
            let receipt_from = match o.one("--from").map_err(TransferError::InvalidArgs)? {
                Some(dev) => Some(resolve_device(invoker, dev, true).await?),
                None => None,
            };
            if command == "wait" {
                let timeout = o.timeout().map_err(TransferError::InvalidArgs)?;
                wait_for_receipts(invoker, &item_ids, receipt_from.as_deref(), timeout, cancel_rx)
                    .await
            } else {
                let snap = call_module(invoker, "assistant.inspect", json!({})).await?;
                evaluate_receipts(&snap, &item_ids, receipt_from.as_deref(), false)
            }
        }
        "cancel" => {
            let item_id = o.required("--item").map_err(TransferError::InvalidArgs)?;
            let res = call_module(invoker, "assistant.cancel", json!({ "itemId": item_id })).await?;
            let cancelled = res.get("cancelled").and_then(Value::as_bool) == Some(true);
            Ok((res, if cancelled { 0 } else { 1 }))
        }
        "pair" => {
            let code_file = o.required("--code-file").map_err(TransferError::InvalidArgs)?;
            let code_text = tokio::fs::read_to_string(code_file)
                .await
                .map_err(|err| TransferError::CommandFailed(err.to_string()))?
                .trim()
                .to_owned();
            let res = call_module(invoker, "pair.import", json!({ "code": code_text })).await?;
            Ok((res, 0))
        }
        "join" => {
            let code_file = o.required("--code-file").map_err(TransferError::InvalidArgs)?;
            let code_text = tokio::fs::read_to_string(code_file)
                .await
                .map_err(|err| TransferError::CommandFailed(err.to_string()))?
                .trim()
                .to_owned();
            let res =
                call_module(invoker, "assistant.link.import", json!({ "code": code_text })).await?;
            Ok((res, 0))
        }
        "invite" => invite(o, invoker).await,
        "public" => {
            if o.positional.len() > 1 {
                return Err(TransferError::InvalidArgs(
                    "public status|join|leave|private".to_owned(),
                ));
            }
            let action = o.positional.first().map(String::as_str).unwrap_or("status");
            if action == "status" {
                return Ok((call_module(invoker, "assistant.inspect", json!({})).await?, 0));
            }
            if !matches!(action, "join" | "leave" | "private") {
                return Err(TransferError::InvalidArgs(
                    "public status|join|leave|private".to_owned(),
                ));
            }
            let changed =
                call_module(invoker, &format!("assistant.public.{action}"), json!({})).await?;
            let identity = call_module(invoker, "assistant.inspect", json!({}))
                .await?
                .get("identity")
                .cloned()
                .unwrap_or(Value::Null);
            Ok((json!({ "result": changed, "identity": identity }), 0))
        }
        "cloud" => cloud(o, invoker).await,
        "drop" => drop_cmd(o, invoker).await,
        _ => Err(TransferError::InvalidArgs(
            "Commands: status, devices, conversations, send, receipts, wait, cancel, pair, join, invite, \
             public status|join|leave|private, cloud accounts|authorize|complete|default|preferences, \
             drop create|list|revoke. All output is JSON; use --json for explicit machine mode."
                .to_owned(),
        )),
    }
}

async fn send(
    o: &Options,
    invoker: &dyn TransferInvoker,
    cancel_rx: watch::Receiver<bool>,
) -> Result<(Value, i32), TransferError> {
    let to = o.one("--to").map_err(TransferError::InvalidArgs)?;
    let conversation = o.one("--conversation").map_err(TransferError::InvalidArgs)?;
    if to.is_some() == conversation.is_some()
        || conversation.is_some_and(|c| c != "shared")
    {
        return Err(TransferError::InvalidArgs(
            "Choose exactly one of --to DEVICE_ID or --conversation shared.".to_owned(),
        ));
    }

    let via = o.one("--via").map_err(TransferError::InvalidArgs)?.unwrap_or("auto");
    if via != "auto" && via != "quark" {
        return Err(TransferError::InvalidArgs(
            "--via must be auto or quark.".to_owned(),
        ));
    }
    if to.is_some() && via == "quark" {
        return Err(TransferError::InvalidArgs(
            "Quark attachments support shared conversations only; private sends cannot use Quark."
                .to_owned(),
        ));
    }
    let receipt_from_opt = o.one("--receipt-from").map_err(TransferError::InvalidArgs)?;
    if to.is_some() && receipt_from_opt.is_some() {
        return Err(TransferError::InvalidArgs(
            "Private sends use the target device's receipts; --receipt-from is for shared sends."
                .to_owned(),
        ));
    }
    let wait_flag = o.flag("--wait");
    if wait_flag && to.is_none() && receipt_from_opt.is_none() {
        return Err(TransferError::InvalidArgs(
            "Shared --wait requires --receipt-from DEVICE_ID.".to_owned(),
        ));
    }
    let wait_timeout = if wait_flag {
        o.timeout().map_err(TransferError::InvalidArgs)?
    } else {
        120.0
    };

    let text = o.one("--text").map_err(TransferError::InvalidArgs)?;
    let paths: Vec<PathBuf> = o
        .many("--file")
        .into_iter()
        .map(|p| make_absolute_lossy(Path::new(p)))
        .collect();
    if text.unwrap_or("").is_empty() && paths.is_empty() {
        return Err(TransferError::InvalidArgs(
            "Provide --text or at least one --file.".to_owned(),
        ));
    }
    for path in &paths {
        if !path.is_file() {
            return Err(TransferError::InvalidArgs(format!(
                "File does not exist: {}",
                path.display()
            )));
        }
    }

    let target = match to {
        Some(t) => Some(resolve_device(invoker, t, false).await?),
        None => None,
    };
    let receiver = match (&target, receipt_from_opt) {
        (Some(t), _) => Some(t.clone()),
        (None, Some(rf)) => Some(resolve_device(invoker, rf, true).await?),
        (None, None) => None,
    };

    if via == "quark" {
        let cloud = call_module(invoker, "cloud.accounts.inspect", json!({})).await?;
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
                accounts.iter().any(|acc| {
                    acc.get("id").and_then(Value::as_str) == selected
                        && acc.get("providerId").and_then(Value::as_str) == Some("quark")
                        && acc.get("status").and_then(Value::as_str) == Some("ready")
                })
            });
        // transferAvailable is learned by the first backend publish; it must not gate enqueue.
        if mode != Some("cloudOnly") || !has_ready_quark {
            return Err(TransferError::InvalidArgs(
                "Quark requires a ready Quark default account and cloud-only mode. \
                 Use transfer cloud default --account ID and transfer cloud preferences --mode cloud-only explicitly."
                    .to_owned(),
            ));
        }
    }

    let path_strings: Vec<Value> = paths
        .iter()
        .map(|p| Value::String(p.to_string_lossy().into_owned()))
        .collect();
    let mut send_args = Map::new();
    send_args.insert(
        "text".to_owned(),
        text.map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null),
    );
    send_args.insert("paths".to_owned(), Value::Array(path_strings));

    if let Some(target_id) = &target {
        send_args.insert("targetDeviceId".to_owned(), Value::String(target_id.clone()));
    } else {
        let inspect = call_module(invoker, "assistant.inspect", json!({})).await?;
        let conv_key = inspect
            .get("identity")
            .and_then(|id| id.get("conversationKey"))
            .cloned()
            .unwrap_or(Value::Null);
        send_args.insert("conversationKey".to_owned(), conv_key);
    }

    let mut sent = call_module(invoker, "assistant.send", Value::Object(send_args)).await?;
    if !wait_flag {
        return Ok((sent, 0));
    }

    let ids: Vec<String> = sent
        .get("itemIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();

    match wait_for_receipts(invoker, &id_refs, receiver.as_deref(), wait_timeout, cancel_rx).await {
        Ok((delivery, code)) => {
            if let Some(obj) = sent.as_object_mut() {
                obj.insert("delivery".to_owned(), delivery);
            }
            Ok((sent, code))
        }
        Err(TransferError::Cancelled) => Err(TransferError::Cancelled),
        Err(err) => Err(TransferError::AcceptedSendWait {
            send_result: sent,
            message: format!(
                "The send was accepted, but receipt waiting failed. Query the returned item IDs instead of sending again. {}",
                err.message()
            ),
        }),
    }
}

async fn invite(o: &Options, invoker: &dyn TransferInvoker) -> Result<(Value, i32), TransferError> {
    let raw_output = o.required("--output").map_err(TransferError::InvalidArgs)?;
    let output_path = make_absolute_lossy(Path::new(raw_output));
    let invitation = call_module(invoker, "assistant.link.export", json!({})).await?;
    let code = invitation
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            TransferError::CommandFailed("Runner returned no shared invitation.".to_owned())
        })?;

    write_new_private_file(&output_path, code.as_bytes())
        .map_err(|err| TransferError::CommandFailed(err.to_string()))?;

    let mut result = Map::new();
    result.insert(
        "filename".to_owned(),
        Value::String(output_path.to_string_lossy().into_owned()),
    );
    for field in ["name", "address", "relayIncluded", "linked", "linkState"] {
        result.insert(
            field.to_owned(),
            invitation.get(field).cloned().unwrap_or(Value::Null),
        );
    }
    Ok((Value::Object(result), 0))
}

fn write_new_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

async fn cloud(o: &Options, invoker: &dyn TransferInvoker) -> Result<(Value, i32), TransferError> {
    if o.positional.len() != 1 {
        return Err(TransferError::InvalidArgs(
            "Choose cloud accounts, authorize, complete, default, or preferences.".to_owned(),
        ));
    }
    match o.positional[0].as_str() {
        "accounts" => Ok((call_module(invoker, "cloud.accounts.inspect", json!({})).await?, 0)),
        "default" => {
            let account = o.required("--account").map_err(TransferError::InvalidArgs)?;
            Ok((
                call_module(
                    invoker,
                    "cloud.accounts.default",
                    json!({ "accountId": account }),
                )
                .await?,
                0,
            ))
        }
        "preferences" => {
            let mode = o.required("--mode").map_err(TransferError::InvalidArgs)?;
            let wire_mode = match mode {
                "auto" => "auto",
                "cloud-only" => "cloudOnly",
                "public-relay" => "publicRelay",
                _ => {
                    return Err(TransferError::InvalidArgs(
                        "--mode must be auto, cloud-only or public-relay.".to_owned(),
                    ));
                }
            };
            Ok((
                call_module(
                    invoker,
                    "cloud.accounts.preferences",
                    json!({ "mode": wire_mode }),
                )
                .await?,
                0,
            ))
        }
        "authorize" => {
            let provider = o.required("--provider").map_err(TransferError::InvalidArgs)?;
            if provider != "quark" && provider != "baidu" {
                return Err(TransferError::InvalidArgs(
                    "--provider must be quark or baidu.".to_owned(),
                ));
            }
            Ok((
                call_module(
                    invoker,
                    "cloud.accounts.authorize.begin",
                    json!({
                        "providerId": provider,
                        "nativeAuthorizationAvailable": true
                    }),
                )
                .await?,
                0,
            ))
        }
        "complete" => {
            let kind = o.required("--kind").map_err(TransferError::InvalidArgs)?;
            if kind != "cookie" && kind != "refreshToken" {
                return Err(TransferError::InvalidArgs(
                    "--kind must be cookie or refreshToken.".to_owned(),
                ));
            }
            let op_id = o.required("--operation").map_err(TransferError::InvalidArgs)?;
            let cred_file = o
                .required("--credential-file")
                .map_err(TransferError::InvalidArgs)?;
            let credential = tokio::fs::read_to_string(cred_file)
                .await
                .map_err(|err| TransferError::CommandFailed(err.to_string()))?
                .trim()
                .to_owned();
            Ok((
                call_module(
                    invoker,
                    "cloud.accounts.authorize.complete",
                    json!({
                        "operationId": op_id,
                        "credentialKind": kind,
                        "credential": credential
                    }),
                )
                .await?,
                0,
            ))
        }
        _ => Err(TransferError::InvalidArgs(
            "Choose cloud accounts, authorize, complete, default, or preferences.".to_owned(),
        )),
    }
}

async fn drop_cmd(o: &Options, invoker: &dyn TransferInvoker) -> Result<(Value, i32), TransferError> {
    if o.positional.len() != 1 {
        return Err(TransferError::InvalidArgs(
            "Choose drop create, list, or revoke.".to_owned(),
        ));
    }
    match o.positional[0].as_str() {
        "create" => {
            let raw_file = o.required("--file").map_err(TransferError::InvalidArgs)?;
            let full_path = make_absolute_lossy(Path::new(raw_file));
            if !full_path.is_file() {
                return Err(TransferError::InvalidArgs(format!(
                    "File does not exist: {}",
                    full_path.display()
                )));
            }
            let mut args = Map::new();
            args.insert(
                "path".to_owned(),
                Value::String(full_path.to_string_lossy().into_owned()),
            );
            if let Some(raw_ttl) = o.one("--ttl").map_err(TransferError::InvalidArgs)? {
                let ttl = raw_ttl.parse::<i64>().map_err(|_| {
                    TransferError::InvalidArgs(
                        "--ttl must be an integer between 60 and 86400 seconds.".to_owned(),
                    )
                })?;
                if !(60..=86_400).contains(&ttl) {
                    return Err(TransferError::InvalidArgs(
                        "--ttl must be an integer between 60 and 86400 seconds.".to_owned(),
                    ));
                }
                args.insert("ttlSeconds".to_owned(), Value::from(ttl));
            }
            if let Some(raw_max) = o
                .one("--max-downloads")
                .map_err(TransferError::InvalidArgs)?
            {
                let max = raw_max.parse::<i64>().map_err(|_| {
                    TransferError::InvalidArgs(
                        "--max-downloads must be 0 (unlimited) or a positive integer.".to_owned(),
                    )
                })?;
                if max < 0 {
                    return Err(TransferError::InvalidArgs(
                        "--max-downloads must be 0 (unlimited) or a positive integer.".to_owned(),
                    ));
                }
                args.insert("maxDownloads".to_owned(), Value::from(max));
            }
            Ok((call_module(invoker, "drop.create", Value::Object(args)).await?, 0))
        }
        "list" => Ok((call_module(invoker, "drop.list", json!({})).await?, 0)),
        "revoke" => {
            let drop_id = o.required("--id").map_err(TransferError::InvalidArgs)?;
            let res = call_module(invoker, "drop.revoke", json!({ "id": drop_id })).await?;
            let revoked = res.get("revoked").and_then(Value::as_bool) == Some(true);
            Ok((res, if revoked { 0 } else { 1 }))
        }
        _ => Err(TransferError::InvalidArgs(
            "Choose drop create, list, or revoke.".to_owned(),
        )),
    }
}

async fn resolve_device(
    invoker: &dyn TransferInvoker,
    value: &str,
    receipt_filter: bool,
) -> Result<String, TransferError> {
    let devices_resp = call_module(invoker, "assistant.devices", json!({})).await?;
    let empty = Vec::new();
    let devices = devices_resp
        .get("devices")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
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
    if receipt_filter && matches.is_empty() {
        return Ok(value.to_owned());
    }
    match matches.as_slice() {
        [single] => single
            .get("deviceId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| TransferError::CommandFailed("Device entry missing deviceId.".to_owned())),
        [] => Err(TransferError::InvalidArgs(format!("Unknown device: {value}"))),
        _ => Err(TransferError::InvalidArgs(format!(
            "Ambiguous device name; use a device ID: {value}"
        ))),
    }
}

/// Evaluates receipt confirmation state for `ids` against an `assistant.inspect` snapshot.
pub fn evaluate_receipts_snapshot(
    snapshot: &Value,
    ids: &[&str],
    receiver: Option<&str>,
    timed_out: bool,
) -> Result<(Value, i32), String> {
    evaluate_receipts(snapshot, ids, receiver, timed_out).map_err(|e| e.message().to_owned())
}

fn evaluate_receipts(
    snapshot: &Value,
    ids: &[&str],
    receiver: Option<&str>,
    timed_out: bool,
) -> Result<(Value, i32), TransferError> {
    let mut items = Vec::with_capacity(ids.len());
    let mut all_confirmed = true;
    let mut any_failed = false;

    let snapshot_items = snapshot.get("items").and_then(Value::as_array);
    for id in ids {
        let item = snapshot_items.and_then(|arr| {
            arr.iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(*id))
        });
        let actual_receiver = receiver
            .or_else(|| item.and_then(|i| i.get("targetDeviceId").and_then(Value::as_str)))
            .ok_or_else(|| {
                TransferError::InvalidArgs(
                    "Shared items require --from DEVICE_ID to identify the requested receiver."
                        .to_owned(),
                )
            })?;
        let state = item
            .and_then(|i| i.get("state").and_then(Value::as_str))
            .unwrap_or("missing");
        let receipts_val = item
            .and_then(|i| i.get("receipts"))
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let confirmed = receipts_val.as_array().is_some_and(|arr| {
            arr.iter().any(|r| {
                r.get("deviceId").and_then(Value::as_str) == Some(actual_receiver)
                    && r.get("itemId").and_then(Value::as_str) == Some(*id)
                    && r.get("savedAt").is_some_and(|v| !v.is_null())
            })
        });

        all_confirmed &= confirmed;
        any_failed |= !confirmed && matches!(state, "failed" | "cancelled" | "missing");

        items.push(json!({
            "itemId": id,
            "state": state,
            "receiverDeviceId": actual_receiver,
            "confirmed": confirmed,
            "receipts": receipts_val,
            "error": item.and_then(|i| i.get("error")).cloned().unwrap_or(Value::Null),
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

    Ok((
        json!({
            "items": items,
            "confirmed": all_confirmed,
            "timedOut": timed_out && !all_confirmed && !any_failed,
        }),
        exit_code,
    ))
}

async fn wait_for_receipts(
    invoker: &dyn TransferInvoker,
    ids: &[&str],
    receiver: Option<&str>,
    timeout_secs: f64,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<(Value, i32), TransferError> {
    if *cancel_rx.borrow() {
        return Err(TransferError::Cancelled);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout_secs);

    // Subscribe before inspecting; replay from sequence zero closes the subscribe/read race.
    let mut events = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => return Err(TransferError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => {
            return Err(TransferError::CommandFailed(
                "Receipt inspection timed out; queued items remain durable.".to_owned(),
            ));
        }
        res = invoker.events() => res.map_err(TransferError::CommandFailed)?,
    };

    let mut last: Option<Value> = None;
    loop {
        let inspect = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel_rx) => return Err(TransferError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => {
                return match last {
                    Some(snap) => evaluate_receipts(&snap, ids, receiver, true),
                    None => Err(TransferError::CommandFailed(
                        "Receipt inspection timed out; queued items remain durable.".to_owned(),
                    )),
                };
            }
            res = call_module(invoker, "assistant.inspect", json!({})) => res?,
        };
        let (summary, code) = evaluate_receipts(&inspect, ids, receiver, false)?;
        let confirmed = summary.get("confirmed").and_then(Value::as_bool) == Some(true);
        if confirmed || code != 0 {
            return Ok((summary, code));
        }
        last = Some(inspect);

        let next = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel_rx) => return Err(TransferError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => {
                return match last {
                    Some(snap) => evaluate_receipts(&snap, ids, receiver, true),
                    None => Err(TransferError::CommandFailed(
                        "Receipt inspection timed out; queued items remain durable.".to_owned(),
                    )),
                };
            }
            res = events.next_event() => res.map_err(TransferError::CommandFailed)?,
        };
        if next.is_none() {
            return Err(TransferError::CommandFailed(
                "Runner event stream closed while waiting for receiver receipts.".to_owned(),
            ));
        }
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

struct Options {
    values: HashMap<String, Vec<String>>,
    positional: Vec<String>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut values: HashMap<String, Vec<String>> = HashMap::new();
        let mut positional = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let key = args[i].as_str();
            if !key.starts_with("--") {
                positional.push(key.to_owned());
                i += 1;
                continue;
            }
            if !ALLOWED_OPTIONS.contains(&key) {
                return Err(format!("Unknown option: {key}"));
            }
            let val = if key == "--json" || key == "--wait" {
                i += 1;
                "true".to_owned()
            } else {
                i += 1;
                let Some(next) = args.get(i) else {
                    return Err(format!("Missing value for {key}"));
                };
                i += 1;
                next.clone()
            };
            values.entry(key.to_owned()).or_default().push(val);
        }
        Ok(Self { values, positional })
    }

    fn many(&self, key: &str) -> Vec<&str> {
        self.values
            .get(key)
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    fn one(&self, key: &str) -> Result<Option<&str>, String> {
        match self.values.get(key).map(Vec::as_slice) {
            None | Some([]) => Ok(None),
            Some([single]) => Ok(Some(single.as_str())),
            Some(_) => Err(format!("Option must appear once: {key}")),
        }
    }

    fn required(&self, key: &str) -> Result<&str, String> {
        self.one(key)?.ok_or_else(|| format!("Missing {key}"))
    }

    fn flag(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    fn timeout(&self) -> Result<f64, String> {
        let raw = self.one("--timeout")?.unwrap_or("120");
        let max_seconds = (u32::MAX - 1) as f64 / 1000.0;
        let parsed = raw.parse::<f64>().map_err(|_| {
            "--timeout must be a positive number of seconds no greater than 4294967.294."
                .to_owned()
        })?;
        if !parsed.is_finite() || parsed <= 0.0 || parsed > max_seconds {
            return Err(
                "--timeout must be a positive number of seconds no greater than 4294967.294."
                    .to_owned(),
            );
        }
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::sync::Notify;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn snapshot(state: &str, receipt_device: &str) -> Value {
        let receipts = if receipt_device.is_empty() {
            json!([])
        } else {
            json!([{
                "itemId": "item-1",
                "deviceId": receipt_device,
                "savedAt": "2026-09-30T00:00:00Z"
            }])
        };
        json!({
            "items": [{
                "id": "item-1",
                "state": state,
                "targetDeviceId": "pixel",
                "receipts": receipts
            }]
        })
    }

    fn no_cancel() -> watch::Receiver<bool> {
        let (_tx, rx) = watch::channel(false);
        rx
    }

    struct FakeInvoker {
        snap: Value,
        commands: Mutex<Vec<String>>,
        last_args: Mutex<Option<Value>>,
        cancel_result: bool,
        fail_secret: bool,
        export_code: Option<String>,
        quark_mode: bool,
        slow_inspect: bool,
        fail_inspect: bool,
    }

    impl FakeInvoker {
        fn new(snap: Value) -> Self {
            Self {
                snap,
                commands: Mutex::new(Vec::new()),
                last_args: Mutex::new(None),
                cancel_result: true,
                fail_secret: false,
                export_code: Some("private-invitation-secret".to_owned()),
                quark_mode: false,
                slow_inspect: false,
                fail_inspect: false,
            }
        }
    }

    struct PendingStream {
        disposed: Option<Arc<AtomicBool>>,
    }

    impl Drop for PendingStream {
        fn drop(&mut self) {
            if let Some(flag) = &self.disposed {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    impl TransferEventStream for PendingStream {
        fn next_event(&mut self) -> BoxFuture<'_, Result<Option<()>, String>> {
            Box::pin(async {
                std::future::pending::<()>().await;
                Ok(None)
            })
        }
    }

    impl TransferInvoker for FakeInvoker {
        fn invoke<'a>(
            &'a self,
            command: &'a str,
            args: Value,
        ) -> BoxFuture<'a, Result<Value, String>> {
            let cmd = command.to_owned();
            self.commands.lock().unwrap().push(cmd.clone());
            *self.last_args.lock().unwrap() = Some(args.clone());
            Box::pin(async move {
                if self.fail_secret {
                    let leaked = args.get("code").and_then(Value::as_str).unwrap_or("secret");
                    return Err(leaked.to_owned());
                }
                if cmd.ends_with("assistant.cancel") {
                    return Ok(json!({ "itemId": "item-1", "cancelled": self.cancel_result }));
                }
                if cmd.ends_with("assistant.link.export") {
                    return Ok(json!({
                        "code": self.export_code,
                        "name": "Desktop",
                        "linkState": "waiting"
                    }));
                }
                if cmd.ends_with("devices") {
                    return Ok(json!({ "devices": [{ "deviceId": "pixel", "name": "Pixel" }] }));
                }
                if self.quark_mode && cmd.ends_with("cloud.accounts.inspect") {
                    return Ok(json!({
                        "preferences": {
                            "mode": "cloudOnly",
                            "defaultAccountId": "quark-account",
                            "transferAvailable": false
                        },
                        "accounts": [{
                            "id": "quark-account",
                            "providerId": "quark",
                            "status": "ready"
                        }]
                    }));
                }
                if self.quark_mode && cmd.ends_with("assistant.inspect") {
                    return Ok(json!({ "identity": { "conversationKey": "shared:self-test" } }));
                }
                if cmd.ends_with("assistant.send") {
                    return Ok(json!({ "accepted": true, "itemIds": ["accepted-item"] }));
                }
                if cmd.ends_with("assistant.inspect") {
                    if self.slow_inspect {
                        std::future::pending::<()>().await;
                    }
                    if self.fail_inspect {
                        return Err("Receipt transport disconnected.".to_owned());
                    }
                }
                Ok(self.snap.clone())
            })
        }

        fn events(&self) -> BoxFuture<'_, Result<Box<dyn TransferEventStream>, String>> {
            Box::pin(async {
                let s: Box<dyn TransferEventStream> = Box::new(PendingStream { disposed: None });
                Ok(s)
            })
        }
    }

    struct DisconnectInvoker {
        subscribed: Arc<Notify>,
        disposed: Arc<AtomicBool>,
        commands: Mutex<Vec<String>>,
    }

    impl TransferInvoker for DisconnectInvoker {
        fn invoke<'a>(
            &'a self,
            command: &'a str,
            _args: Value,
        ) -> BoxFuture<'a, Result<Value, String>> {
            self.commands.lock().unwrap().push(command.to_owned());
            Box::pin(async { Ok(snapshot("queued", "")) })
        }

        fn events(&self) -> BoxFuture<'_, Result<Box<dyn TransferEventStream>, String>> {
            let subscribed = Arc::clone(&self.subscribed);
            let disposed = Arc::clone(&self.disposed);
            Box::pin(async move {
                subscribed.notify_one();
                let s: Box<dyn TransferEventStream> =
                    Box::new(PendingStream { disposed: Some(disposed) });
                Ok(s)
            })
        }
    }

    #[test]
    fn receipt_evaluation_matches_legacy_semantics() {
        let (other, code) =
            evaluate_receipts_snapshot(&snapshot("stored", "laptop"), &["item-1"], Some("pixel"), true)
                .unwrap();
        assert_eq!(code, 3);
        assert_eq!(other["confirmed"], false);
        assert_eq!(other["timedOut"], true);

        let (ok, code) =
            evaluate_receipts_snapshot(&snapshot("stored", "pixel"), &["item-1"], Some("pixel"), true)
                .unwrap();
        assert_eq!(code, 0);
        assert_eq!(ok["confirmed"], true);
        assert_eq!(ok["timedOut"], false);

        for state in ["failed", "cancelled"] {
            let (fail, code) =
                evaluate_receipts_snapshot(&snapshot(state, ""), &["item-1"], Some("pixel"), true)
                    .unwrap();
            assert_eq!(code, 1);
            assert_eq!(fail["timedOut"], false);
        }
    }

    #[tokio::test]
    async fn disconnect_releases_subscription_without_cancelling_transfer() {
        let invoker = Arc::new(DisconnectInvoker {
            subscribed: Arc::new(Notify::new()),
            disposed: Arc::new(AtomicBool::new(false)),
            commands: Mutex::new(Vec::new()),
        });
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let notify = Arc::clone(&invoker.subscribed);
        let inv_clone = Arc::clone(&invoker);

        let task = tokio::spawn(async move {
            let mut out = Vec::new();
            let mut err = Vec::new();
            run_transfer_with_invoker(
                &vec_s(&["wait", "--item", "item-1", "--timeout", "600"]),
                &mut out,
                &mut err,
                Some(inv_clone.as_ref()),
                cancel_rx,
            )
            .await
        });

        notify.notified().await;
        let _ = cancel_tx.send(true);
        let code = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code, 130);
        assert!(invoker.disposed.load(Ordering::SeqCst));
        assert!(!invoker
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "file-transfer.assistant.cancel"));
    }

    #[tokio::test]
    async fn private_quark_and_invalid_timeout_fail_before_enqueue() {
        let inv = FakeInvoker::new(snapshot("queued", ""));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_transfer_with_invoker(
            &vec_s(&["send", "--to", "pixel", "--text", "hi", "--via", "quark", "--json"]),
            &mut out,
            &mut err,
            Some(&inv),
            no_cancel(),
        )
        .await;
        assert_eq!(code, 2);
        assert!(inv.commands.lock().unwrap().is_empty());
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1);
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["ok"], false);

        for bad in ["-1", "1e20", "4294968"] {
            let mut out = Vec::new();
            let code = run_transfer_with_invoker(
                &vec_s(&["send", "--to", "pixel", "--text", "hi", "--wait", "--timeout", bad]),
                &mut out,
                &mut Vec::new(),
                Some(&inv),
                no_cancel(),
            )
            .await;
            assert_eq!(code, 2, "timeout={bad}");
        }
        assert!(inv.commands.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn wait_timeout_cancel_and_public_room_match_parity() {
        let inv = FakeInvoker::new(snapshot("queued", ""));
        let mut out = Vec::new();
        let code = run_transfer_with_invoker(
            &vec_s(&["wait", "--item", "item-1", "--from", "pixel", "--timeout", "0.03", "--json"]),
            &mut out,
            &mut Vec::new(),
            Some(&inv),
            no_cancel(),
        )
        .await;
        assert_eq!(code, 3);
        let val: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(val["data"]["timedOut"], true);
        assert!(!inv
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "file-transfer.assistant.cancel"));

        let mut refused = FakeInvoker::new(snapshot("queued", ""));
        refused.cancel_result = false;
        let mut out = Vec::new();
        let code = run_transfer_with_invoker(
            &vec_s(&["cancel", "--item", "already-saved", "--json"]),
            &mut out,
            &mut Vec::new(),
            Some(&refused),
            no_cancel(),
        )
        .await;
        assert_eq!(code, 1);
        let val: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(val["error"]["code"], "cancellation_refused");

        let pub_inv = FakeInvoker::new(snapshot("queued", ""));
        let code = run_transfer_with_invoker(
            &vec_s(&["public", "join", "--json"]),
            &mut Vec::new(),
            &mut Vec::new(),
            Some(&pub_inv),
            no_cancel(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(
            *pub_inv.commands.lock().unwrap(),
            vec!["file-transfer.assistant.public.join", "file-transfer.assistant.inspect"]
        );
    }

    #[tokio::test]
    async fn secret_operations_never_leak_and_invite_writes_private_file() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mpt-cli-transfer-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();

        let code_file = root.join("invite-in.txt");
        std::fs::write(&code_file, "private-invitation-secret").unwrap();
        let mut failing = FakeInvoker::new(snapshot("queued", ""));
        failing.fail_secret = true;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_transfer_with_invoker(
            &vec_s(&["pair", "--code-file", &code_file.to_string_lossy(), "--json"]),
            &mut out,
            &mut err,
            Some(&failing),
            no_cancel(),
        )
        .await;
        assert_eq!(code, 1);
        assert!(!String::from_utf8(out).unwrap().contains("private-invitation-secret"));
        assert!(!String::from_utf8(err).unwrap().contains("private-invitation-secret"));

        let out_file = root.join("invite-out.txt");
        let exporter = FakeInvoker::new(snapshot("queued", ""));
        let mut out = Vec::new();
        let code = run_transfer_with_invoker(
            &vec_s(&["invite", "--output", &out_file.to_string_lossy(), "--json"]),
            &mut out,
            &mut Vec::new(),
            Some(&exporter),
            no_cancel(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(
            std::fs::read_to_string(&out_file).unwrap(),
            "private-invitation-secret"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("private-invitation-secret"));
        let val: Value = serde_json::from_str(&text).unwrap();
        assert!(val["data"].get("code").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn accepted_send_preserves_ids_on_wait_failure() {
        for slow in [false, true] {
            let mut inv = FakeInvoker::new(snapshot("queued", ""));
            inv.fail_inspect = !slow;
            inv.slow_inspect = slow;
            let mut out = Vec::new();
            let code = run_transfer_with_invoker(
                &vec_s(&["send", "--to", "pixel", "--text", "queued once", "--wait", "--timeout", "0.05", "--json"]),
                &mut out,
                &mut Vec::new(),
                Some(&inv),
                no_cancel(),
            )
            .await;
            assert_ne!(code, 0, "slow={slow}");
            let val: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(val["ok"], false);
            assert_eq!(val["data"]["itemIds"][0], "accepted-item");
            assert_eq!(val["error"]["code"], "receipt_wait_failed");
            assert_eq!(
                inv.commands
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| c.ends_with("assistant.send"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn quark_first_publish_and_cloud_preferences_wire_format() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mpt-cli-quark-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("attachment.txt");
        std::fs::write(&file, "first attachment").unwrap();

        let mut quark_inv = FakeInvoker::new(snapshot("queued", ""));
        quark_inv.quark_mode = true;
        let mut out = Vec::new();
        let code = run_transfer_with_invoker(
            &vec_s(&["send", "--conversation", "shared", "--file", &file.to_string_lossy(), "--via", "quark", "--json"]),
            &mut out,
            &mut Vec::new(),
            Some(&quark_inv),
            no_cancel(),
        )
        .await;
        assert_eq!(code, 0);
        let val: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(val["data"]["accepted"], true);

        let pref_inv = FakeInvoker::new(snapshot("queued", ""));
        let code = run_transfer_with_invoker(
            &vec_s(&["cloud", "preferences", "--mode", "public-relay", "--json"]),
            &mut Vec::new(),
            &mut Vec::new(),
            Some(&pref_inv),
            no_cancel(),
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(
            pref_inv.last_args.lock().unwrap().as_ref().unwrap()["mode"],
            "publicRelay"
        );
        assert!(
            pref_inv
                .last_args
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .get("accountId")
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
