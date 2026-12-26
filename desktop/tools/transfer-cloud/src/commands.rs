//! Command dispatch table and Tokio background service loops for `mpt-transfer-cloud`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::Utc;
use reqwest::StatusCode;
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::assistant_sync::{AssistantSync, AssistantSyncHooks, AssistantSyncLimits};
use crate::context::CloudContext;
use crate::models::{
    AssistantIdentity, AssistantItem, AssistantItemKind, AssistantItemState, AssistantManifest,
    AssistantPreferences, AssistantReceipt, BatchResult, CLOUD_PENDING_REASON,
    CloudAttachmentOffer, CloudConnection, CloudFile, CloudPayloadMapping, CloudShareLocator,
    CommandDescriptor, FileResult, LinkCodePayload, PROVENANCE_PAIRED_INBOX, PublicInboxItem,
    PublicInboxItemKind, default_cloud_providers, set_cloud_mode, set_default_cloud_account,
};
use crate::openlist_accounts::OpenListCloudAccountClient;
use crate::openlist_setup::connect_relay_account;
use crate::public_inbox::{
    INBOX_RELAY_PUBLIC, INBOX_RELAY_TAIL, InboxRelay, PublicInboxClient, PublicInboxError,
    PublicInboxErrorKind, PublicInboxReceipt, PublicInboxRetryPolicy,
};
use crate::public_relay::{
    CloudRelayClient, PublicRelayAuthError, SharedLocatorClient, SharedLocatorTransfer,
    SharedRelayRoute, request_public_room_authorization,
};
use crate::redact::{
    format_rfc3339_o, new_id_hex_32, new_relay_password, parse_iso_timestamp, redact_secrets,
};
use crate::secrets::MODULE_ID;
use crate::stores::{read_relay_account, write_relay_account};
use crate::validation::{
    AUTOMATIC_DOWNLOAD_LIMIT, MAX_PAYLOAD_BYTES, MAX_TEXT_CHARACTERS, commit_file,
    display_file_name, is_absolute_path, is_any_hex_32, parse_batch_paths, partial_path,
    validate_conversation_key, validate_device_id, validate_draft_text, validate_file_name,
};
use crate::webdav::{OpenListClient, RelayUnavailableError};

const SELF_TARGET_NAME: &str = "文件传输助手";
const OFFLINE_RECEIVE_SYNC_SECONDS: u64 = 60;

/// Exact command IDs handled by `mpt-transfer-cloud`.
pub const HANDLED_COMMANDS: &[&str] = &[
    // Legacy cloud & OpenList WebDAV commands
    "file-transfer.send.cloud",
    "file-transfer.cloud.list",
    "file-transfer.cloud.download",
    "file-transfer.cloud.check",
    "file-transfer.cloud.export",
    "file-transfer.cloud.import",
    "file-transfer.cancel",
    "file-transfer.openlist.start",
    "file-transfer.openlist.connect",
    "file-transfer.openlist.stop",
    // Cloud provider account commands
    "file-transfer.cloud.accounts.inspect",
    "file-transfer.cloud.accounts.authorize.begin",
    "file-transfer.cloud.accounts.authorize.status",
    "file-transfer.cloud.accounts.authorize.cancel",
    "file-transfer.cloud.accounts.authorize.complete",
    "file-transfer.cloud.accounts.default",
    "file-transfer.cloud.accounts.pause",
    "file-transfer.cloud.accounts.disconnect",
    "file-transfer.cloud.accounts.folders",
    "file-transfer.cloud.accounts.directory",
    "file-transfer.cloud.accounts.preferences",
    // Assistant public room commands
    "file-transfer.assistant.public.join",
    "file-transfer.assistant.public.leave",
    "file-transfer.assistant.public.private",
    // Assistant cloud & relay commands (documented integration with file-transfer/C05)
    "file-transfer.assistant.inspect",
    "file-transfer.assistant.send",
    "file-transfer.assistant.sync",
    "file-transfer.assistant.retry",
    "file-transfer.assistant.cancel",
    "file-transfer.assistant.open",
    "file-transfer.assistant.storage.inspect",
    "file-transfer.assistant.storage.clean",
    "file-transfer.assistant.preferences.inspect",
    "file-transfer.assistant.preferences.update",
    "file-transfer.assistant.link.export",
    "file-transfer.assistant.link.preview",
    "file-transfer.assistant.link.import",
];

pub fn handles_command(command: &str) -> bool {
    HANDLED_COMMANDS.contains(&command)
}

pub fn command_descriptors() -> Vec<CommandDescriptor> {
    HANDLED_COMMANDS
        .iter()
        .map(|&id| {
            let name = id.strip_prefix("file-transfer.").unwrap_or(id);
            let timeout_ms = if name == "assistant.open" {
                -1
            } else if matches!(name, "openlist.start" | "cloud.accounts.authorize.complete") {
                1_200_000
            } else {
                60_000
            };
            let subtitle = if name.starts_with("assistant.public.") {
                "公屏与授权"
            } else {
                "文件互传"
            };
            CommandDescriptor {
                id: id.to_string(),
                module_id: MODULE_ID.to_string(),
                name: name.to_string(),
                subtitle: subtitle.to_string(),
                kind: "action".to_string(),
                timeout_ms,
                supports_cancellation: true,
            }
        })
        .collect()
}

pub async fn execute_in_context(
    ctx: &Arc<CloudContext>,
    command: &str,
    args: Value,
) -> Result<Value> {
    let cancel = CancellationToken::new();
    let res = execute_inner(ctx, command, args, &cancel).await;
    res.map_err(|err| anyhow::anyhow!("{}", redact_secrets(&err.to_string())))
}

async fn execute_inner(
    ctx: &Arc<CloudContext>,
    command: &str,
    args: Value,
    cancel: &CancellationToken,
) -> Result<Value> {
    match command {
        "file-transfer.cancel" => {
            if let Some(tok) = ctx
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_transfer_cancel
                .clone()
            {
                tok.cancel();
            }
            Ok(json!({ "cancelled": true }))
        }
        "file-transfer.send.cloud" => begin_cloud_transfer(ctx, args, false).await,
        "file-transfer.cloud.download" => begin_cloud_transfer(ctx, args, true).await,
        "file-transfer.cloud.check" => cmd_cloud_check(ctx, cancel).await,
        "file-transfer.cloud.list" => cmd_cloud_list(ctx, cancel).await,
        "file-transfer.cloud.export" => cmd_cloud_export(ctx).await,
        "file-transfer.cloud.import" => cmd_cloud_import(ctx, &args, cancel).await,
        "file-transfer.openlist.start" => cmd_openlist_start(ctx, cancel).await,
        "file-transfer.openlist.stop" => cmd_openlist_stop(ctx).await,
        "file-transfer.openlist.connect" => cmd_openlist_connect(ctx, &args, cancel).await,
        "file-transfer.assistant.public.join" => public_room_action(ctx, "join", cancel).await,
        "file-transfer.assistant.public.leave" => public_room_action(ctx, "leave", cancel).await,
        "file-transfer.assistant.public.private" => public_room_action(ctx, "private", cancel).await,
        "file-transfer.assistant.inspect" => cmd_assistant_inspect(ctx).await,
        "file-transfer.assistant.send" => cmd_assistant_send(ctx, &args).await,
        "file-transfer.assistant.sync" => cmd_assistant_sync(ctx, cancel).await,
        "file-transfer.assistant.retry" => cmd_assistant_retry(ctx, &args, cancel).await,
        "file-transfer.assistant.cancel" => cmd_assistant_cancel(ctx, &args).await,
        "file-transfer.assistant.open" => cmd_assistant_open(ctx, &args, cancel).await,
        "file-transfer.assistant.storage.inspect" => {
            let files = ctx.assistant_store.inspect_storage().await?;
            Ok(json!({ "files": files }))
        }
        "file-transfer.assistant.storage.clean" => cmd_assistant_storage_clean(ctx, &args).await,
        "file-transfer.assistant.preferences.inspect" => cmd_assistant_prefs_inspect(ctx).await,
        "file-transfer.assistant.preferences.update" => cmd_assistant_prefs_update(ctx, &args).await,
        "file-transfer.assistant.link.export" => cmd_assistant_link_export(ctx).await,
        "file-transfer.assistant.link.preview" => cmd_assistant_link_preview(&args),
        "file-transfer.assistant.link.import" => cmd_assistant_link_import(ctx, &args).await,
        other if other.starts_with("file-transfer.cloud.accounts.") => {
            let sub = &other["file-transfer.cloud.accounts.".len()..];
            cmd_cloud_accounts(ctx, sub, &args, cancel).await
        }
        _ => bail!("未知的文件互传云端/中转操作：{command}。"),
    }
}

// ---- Legacy WebDAV cloud commands -------------------------------------------------------------

async fn build_cloud_client(ctx: &CloudContext) -> Result<OpenListClient> {
    let url = ctx.setting_string("webDavUrl").await?;
    let user = ctx.setting_string("username").await?;
    let pass = ctx
        .secret("password")?
        .ok_or_else(|| anyhow::anyhow!("请先保存 OpenList 密码。"))?;
    OpenListClient::new(&url, &user, &pass)
}

async fn cmd_cloud_check(ctx: &CloudContext, cancel: &CancellationToken) -> Result<Value> {
    let cloud = build_cloud_client(ctx).await?;
    let res = tokio::time::timeout(Duration::from_secs(8), cloud.check(cancel)).await;
    match res {
        Ok(Ok(())) => {
            ctx.note_cloud_reachable();
            Ok(json!({ "connected": true }))
        }
        Ok(Err(err)) => {
            let msg = format!("连接中转网盘失败：{}", redact_secrets(&err.to_string()));
            ctx.note_cloud_unreachable(msg.clone());
            bail!("{msg}");
        }
        Err(_) => {
            let msg = "连接中转网盘超时，请检查地址、网络和网盘状态。".to_string();
            ctx.note_cloud_unreachable(msg.clone());
            bail!("{msg}");
        }
    }
}

async fn cmd_cloud_list(ctx: &CloudContext, cancel: &CancellationToken) -> Result<Value> {
    let cloud = build_cloud_client(ctx).await?;
    let device_id = ctx.setting_string("deviceId").await?;
    match cloud.list(&device_id, cancel).await {
        Ok(items) => {
            ctx.note_cloud_reachable();
            Ok(serde_json::to_value(items)?)
        }
        Err(err) => {
            let msg = format!("读取中转收件箱失败：{}", redact_secrets(&err.to_string()));
            ctx.note_cloud_unreachable(msg.clone());
            bail!("{msg}");
        }
    }
}

async fn cmd_cloud_export(ctx: &CloudContext) -> Result<Value> {
    let url = ctx.setting_string("webDavUrl").await?;
    let username = ctx.setting_string("username").await?;
    let password = ctx.secret("password")?.unwrap_or_default();
    let conn = CloudConnection {
        url,
        username,
        password,
    };
    Ok(json!({ "code": conn.encode()? }))
}

async fn cmd_cloud_import(
    ctx: &CloudContext,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<Value> {
    let code = read_str(args, "code").unwrap_or("");
    let connection = CloudConnection::decode(code)?;
    let cloud = OpenListClient::new(&connection.url, &connection.username, &connection.password)?;
    if let Err(err) = cloud.check(cancel).await {
        let msg = format!("连接中转网盘失败：{}", redact_secrets(&err.to_string()));
        ctx.note_cloud_unreachable(msg.clone());
        bail!("{msg}");
    }
    let _guard = ctx.operations_gate.lock().await;
    {
        if ctx
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_transfer_running
        {
            bail!("请等待当前传输结束。");
        }
    }
    ctx.save_secret("password", &connection.password)?;
    {
        let mut settings = ctx.ensure_settings_loaded().await?;
        settings.insert("webDavUrl".to_string(), json!(connection.url));
        settings.insert("username".to_string(), json!(connection.username));
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settings = Some(settings);
    }
    ctx.invalidate_cloud_relay();
    ctx.persist_settings().await?;
    ctx.note_cloud_reachable();
    Ok(json!({ "connected": true }))
}

async fn begin_cloud_transfer(
    ctx: &Arc<CloudContext>,
    args: Value,
    is_download: bool,
) -> Result<Value> {
    let _op_guard = ctx.operations_gate.lock().await;
    if ctx
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .active_transfer_running
    {
        bail!("已有传输正在进行。");
    }
    let paths = if is_download {
        Vec::new()
    } else {
        parse_batch_paths(&args)?
    };
    if !is_download && paths.is_empty() {
        bail!("请先选择文件。");
    }
    let download_file: Option<CloudFile> = if is_download {
        let node = args
            .get("file")
            .filter(|v| v.is_object())
            .ok_or_else(|| anyhow::anyhow!("请选择要下载的收件文件。"))?;
        let parsed: CloudFile = serde_json::from_value(node.clone())
            .map_err(|_| anyhow::anyhow!("收件记录无效。"))?;
        parsed.validate()?;
        Some(parsed)
    } else {
        None
    };

    if let Some(peer_id) = read_str(&args, "peerId") {
        let mut settings = ctx.ensure_settings_loaded().await?;
        settings.insert("lastPeer".to_string(), json!(peer_id));
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settings = Some(settings);
        ctx.persist_settings().await?;
    }

    let transfer_cancel = CancellationToken::new();
    let name = if let Some(ref f) = download_file {
        f.name.clone()
    } else if paths.len() > 1 {
        format!("{} 个文件", paths.len())
    } else {
        display_file_name(&paths[0])
    };
    {
        let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_transfer_cancel = Some(transfer_cancel.clone());
        st.active_transfer_running = true;
    }

    let batch_id = args
        .get("batchId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ctx_bg = Arc::clone(ctx);
    let args_bg = args.clone();
    tokio::spawn(async move {
        let mut outcomes: Vec<FileResult> = Vec::new();
        let mut fallback_state = "failed";
        let mut fallback_message = String::new();
        ctx_bg.set_active_transfer(&name);

        let run_res: Result<()> = async {
            if let Some(ref item) = download_file {
                let cloud = build_cloud_client(&ctx_bg).await?;
                let device_id = ctx_bg.setting_string("deviceId").await?;
                let receive_dir = PathBuf::from(ctx_bg.setting_string("receiveDirectory").await?);
                let peer_label = ctx_bg.peer_label(&item.sender).await;
                let ctx_p = Arc::clone(&ctx_bg);
                let item_name = item.name.clone();
                let peer_p = peer_label.clone();
                let progress = move |done: i64, total: i64| {
                    ctx_p.record_transfer(
                        &item_name,
                        done,
                        total,
                        "downloading",
                        "",
                        "receive",
                        &peer_p,
                        "",
                    );
                };
                let saved = cloud
                    .download(&device_id, item, &receive_dir, Some(&progress), &transfer_cancel)
                    .await?;
                if let Err(pub_err) = publish_downloaded_to_host(&ctx_bg, &saved).await {
                    ctx_bg.note_cloud_reachable();
                    let msg = format!(
                        "文件已下载到收件文件夹，但发布到系统下载目录失败：{} 重新开启接收或重启应用会自动重试发布。",
                        redact_secrets(&pub_err.to_string())
                    );
                    ctx_bg.record_transfer(&item.name, 0, 0, "failed", &msg, "receive", &peer_label, "");
                    fallback_message = redact_secrets(&pub_err.to_string());
                    return Ok(());
                }
                ctx_bg.note_cloud_reachable();
                outcomes.push(FileResult {
                    path: String::new(),
                    name: item.name.clone(),
                    state: "completed".to_string(),
                    delivery: "relay-downloaded".to_string(),
                    peer: peer_label.clone(),
                    message: String::new(),
                });
                ctx_bg.record_transfer(
                    &item.name,
                    item.size,
                    item.size,
                    "completed",
                    "",
                    "receive",
                    &peer_label,
                    "relay-downloaded",
                );
                return Ok(());
            }

            let sender = ctx_bg.setting_string("deviceId").await?;
            let recipient = match read_str(&args_bg, "peerId") {
                Some(p) if !p.is_empty() => p.to_string(),
                _ => ctx_bg.setting_string("recipient").await?,
            };
            let target = ctx_bg.peer_label(&recipient).await;
            let mut any_ok = false;
            for p in &paths {
                let item_name = display_file_name(p);
                if transfer_cancel.is_cancelled() {
                    outcomes.push(FileResult {
                        path: p.clone(),
                        name: item_name.clone(),
                        state: "cancelled".to_string(),
                        delivery: String::new(),
                        peer: target.clone(),
                        message: "已取消。".to_string(),
                    });
                    ctx_bg.record_transfer(&item_name, 0, 0, "cancelled", "已取消。", "send", &target, "");
                    continue;
                }
                let cloud = match build_cloud_client(&ctx_bg).await {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = redact_secrets(&e.to_string());
                        outcomes.push(FileResult {
                            path: p.clone(),
                            name: item_name.clone(),
                            state: "failed".to_string(),
                            delivery: String::new(),
                            peer: target.clone(),
                            message: msg.clone(),
                        });
                        ctx_bg.record_transfer(&item_name, 0, 0, "failed", &msg, "send", &target, "");
                        continue;
                    }
                };
                let ctx_p = Arc::clone(&ctx_bg);
                let name_p = item_name.clone();
                let target_p = target.clone();
                let progress: Arc<dyn Fn(i64, i64) + Send + Sync> = Arc::new(move |done, total| {
                    ctx_p.record_transfer(
                        &name_p,
                        done,
                        total,
                        "uploading",
                        "",
                        "send",
                        &target_p,
                        "",
                    );
                });
                match cloud
                    .upload(
                        Path::new(p),
                        &recipient,
                        &sender,
                        Some(progress),
                        &transfer_cancel,
                    )
                    .await
                {
                    Ok(item) => {
                        any_ok = true;
                        outcomes.push(FileResult {
                            path: p.clone(),
                            name: item_name.clone(),
                            state: "completed".to_string(),
                            delivery: "relay-uploaded".to_string(),
                            peer: target.clone(),
                            message: String::new(),
                        });
                        ctx_bg.record_transfer(
                            &item_name,
                            item.size,
                            item.size,
                            "completed",
                            "",
                            "send",
                            &target,
                            "relay-uploaded",
                        );
                    }
                    Err(_) if transfer_cancel.is_cancelled() => {
                        outcomes.push(FileResult {
                            path: p.clone(),
                            name: item_name.clone(),
                            state: "cancelled".to_string(),
                            delivery: String::new(),
                            peer: target.clone(),
                            message: "已取消。".to_string(),
                        });
                        ctx_bg.record_transfer(&item_name, 0, 0, "cancelled", "已取消。", "send", &target, "");
                    }
                    Err(e) => {
                        let msg = redact_secrets(&e.to_string());
                        outcomes.push(FileResult {
                            path: p.clone(),
                            name: item_name.clone(),
                            state: "failed".to_string(),
                            delivery: String::new(),
                            peer: target.clone(),
                            message: msg.clone(),
                        });
                        ctx_bg.record_transfer(&item_name, 0, 0, "failed", &msg, "send", &target, "");
                    }
                }
            }
            if any_ok {
                ctx_bg.note_cloud_reachable();
            }
            Ok(())
        }
        .await;

        if let Err(err) = run_res {
            if transfer_cancel.is_cancelled() {
                fallback_state = "cancelled";
                fallback_message = "传输已取消。".to_string();
            } else {
                fallback_message = redact_secrets(&err.to_string());
            }
            ctx_bg.record_transfer(&name, 0, 0, fallback_state, &fallback_message, "", "", "");
        }
        ctx_bg.clear_active_transfer();
        if outcomes.is_empty() {
            for p in &paths {
                outcomes.push(FileResult {
                    path: p.clone(),
                    name: display_file_name(p),
                    state: fallback_state.to_string(),
                    delivery: String::new(),
                    peer: String::new(),
                    message: fallback_message.clone(),
                });
            }
            if let Some(ref item) = download_file {
                outcomes.push(FileResult {
                    path: String::new(),
                    name: item.name.clone(),
                    state: fallback_state.to_string(),
                    delivery: String::new(),
                    peer: String::new(),
                    message: fallback_message.clone(),
                });
            }
        }
        {
            let mut st = ctx_bg.state.lock().unwrap_or_else(|e| e.into_inner());
            st.finished_batch = Some(BatchResult {
                id: batch_id,
                outcomes,
            });
            st.active_transfer_running = false;
            st.active_transfer_cancel = None;
        }
        ctx_bg.emit_event("transfer.idle", json!({}));
    });

    Ok(json!({ "started": true }))
}

async fn publish_downloaded_to_host(ctx: &CloudContext, path: &Path) -> Result<Option<String>> {
    let publisher = ctx
        .overrides
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .download_publisher
        .clone();
    let Some(pub_hook) = publisher else {
        return Ok(None);
    };
    let _guard = ctx.publishing_gate.lock().await;
    let path_str = path.to_string_lossy().to_string();
    match pub_hook.publish_and_locate(path).await {
        Ok(loc) => {
            let _ = ctx.publish_queue.remove(&path_str).await;
            Ok(loc)
        }
        Err(err) => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file");
            let _ = ctx.publish_queue.add(&path_str, name).await;
            Err(err)
        }
    }
}

// ---- OpenList managed runtime commands --------------------------------------------------------

async fn cmd_openlist_start(ctx: &CloudContext, cancel: &CancellationToken) -> Result<Value> {
    let listen = ctx.setting_string("listenAddress").await?;
    let addr = if cfg!(target_os = "android") || listen.trim().is_empty() {
        "127.0.0.1".to_string()
    } else {
        listen
    };
    openlist_start_managed(ctx, &addr, cancel).await
}

/// Starts the managed OpenList process at `listen_address` and updates the cached status snapshot.
pub async fn openlist_start_managed(
    ctx: &CloudContext,
    listen_address: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    let _guard = ctx.operations_gate.lock().await;
    let addr = if cfg!(target_os = "android") || listen_address.trim().is_empty() {
        "127.0.0.1"
    } else {
        listen_address.trim()
    };
    let admin_url = {
        let mut ol = ctx.openlist.lock().await;
        if let Some(initial_pw) = ol.initialize_admin(cancel).await? {
            ctx.save_secret("openlist-admin", &initial_pw)?;
        }
        ol.start(addr, cancel).await?;
        ol.admin_url()
    };
    ctx.set_openlist_status_cache(true, admin_url.clone());
    let pw = ctx.secret("openlist-admin")?;
    Ok(json!({ "adminUrl": admin_url, "password": pw }))
}

async fn cmd_openlist_stop(ctx: &CloudContext) -> Result<Value> {
    openlist_stop_managed(ctx).await
}

/// Stops the managed OpenList process and clears the cached status snapshot.
pub async fn openlist_stop_managed(ctx: &CloudContext) -> Result<Value> {
    let _guard = ctx.operations_gate.lock().await;
    let mut ol = ctx.openlist.lock().await;
    ol.stop().await;
    ctx.set_openlist_status_cache(false, String::new());
    Ok(json!({ "stopped": true }))
}

/// Configures the managed OpenList dedicated WebDAV account and saves credentials without mutating
/// `preferences.json` (the caller persists `webDavUrl`/`username` so one runtime owns settings).
pub async fn openlist_connect_account(
    ctx: &CloudContext,
    raw_dir: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    let _guard = ctx.operations_gate.lock().await;
    let admin_url_str = {
        let mut ol = ctx.openlist.lock().await;
        if !ol.is_running() {
            ctx.set_openlist_status_cache(false, String::new());
            bail!("请先启用本机 OpenList。");
        }
        ol.admin_url()
    };
    let admin_url = Url::parse(&admin_url_str)?;
    let admin_pw = ctx
        .secret("openlist-admin")?
        .ok_or_else(|| anyhow::anyhow!("本机网盘服务凭据不可用。"))?;
    let dir_url = Url::parse(raw_dir).map_err(|_| anyhow::anyhow!("WebDAV 目录地址无效。"))?;
    let relay_password = match ctx.secret("managed-relay")? {
        Some(existing) if !existing.is_empty() => existing,
        _ => new_relay_password()?,
    };
    let account_path = ctx.root.join("relay-account.json");
    let existing_account = read_relay_account(&account_path).await?;
    let account = connect_relay_account(
        &admin_url,
        &admin_pw,
        &dir_url,
        &relay_password,
        existing_account.as_ref(),
        cancel,
    )
    .await?;
    write_relay_account(&account_path, &account).await?;
    ctx.save_secret("managed-relay", &relay_password)?;
    ctx.save_secret("password", &relay_password)?;
    let dav_root = admin_url.join("/dav/")?.to_string();
    Ok(json!({
        "connected": true,
        "webDavUrl": dav_root,
        "username": account.username,
    }))
}

async fn cmd_openlist_connect(
    ctx: &CloudContext,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<Value> {
    let raw_dir = read_str(args, "url").unwrap_or("");
    let res = openlist_connect_account(ctx, raw_dir, cancel).await?;
    {
        let _guard = ctx.operations_gate.lock().await;
        let mut settings = ctx.ensure_settings_loaded().await?;
        settings.insert("webDavUrl".to_string(), res["webDavUrl"].clone());
        settings.insert("username".to_string(), res["username"].clone());
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settings = Some(settings);
        ctx.persist_settings().await?;
    }
    ctx.invalidate_cloud_relay();
    let cloud = build_cloud_client(ctx).await?;
    if let Err(err) = cloud.check(cancel).await {
        let msg = format!("连接中转网盘失败：{}", redact_secrets(&err.to_string()));
        ctx.note_cloud_unreachable(msg.clone());
        bail!("{msg}");
    }
    ctx.note_cloud_reachable();
    Ok(json!({ "connected": true }))
}

/// Public entry for delegating `file-transfer.cloud.accounts.*` subcommands from sibling crates.
pub async fn execute_cloud_account_subcommand(
    ctx: &Arc<CloudContext>,
    subcommand: &str,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<Value> {
    cmd_cloud_accounts(ctx, subcommand, args, cancel).await
}

/// Public entry for running one assistant cloud/relay/shared-locator sync pass from sibling crates.
pub async fn sync_assistant_pass(
    ctx: &Arc<CloudContext>,
    cancel: &CancellationToken,
) -> Result<(crate::assistant_sync::AssistantSyncResult, String)> {
    run_relay_pass(ctx, cancel).await
}

/// Public entry for restoring/downloading an assistant attachment from paired inbox or shared relay.
pub async fn ensure_local_assistant_item(
    ctx: &Arc<CloudContext>,
    item_id: &str,
    cancel: &CancellationToken,
) -> Result<crate::models::AssistantOpenTarget> {
    let device_id = ctx.setting_string("deviceId").await?;
    let state = ctx.assistant_store.load().await?;
    let item = state
        .find(item_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("未找到该条目。"))?;
    let target = item.open_target();
    if !target.needs_download {
        return Ok(target);
    }
    if item.kind == AssistantItemKind::Text {
        bail!("这条消息没有可打开的内容。");
    }
    if (item.provenance.as_deref() == Some(PROVENANCE_PAIRED_INBOX)
        || item.target_device_id.as_deref() == Some(device_id.as_str()))
        && item.sender_device_id != device_id
    {
        restore_inbox_attachment(ctx, &item, cancel).await?;
        let refreshed = ctx.assistant_store.load().await?;
        return Ok(refreshed
            .find(item_id)
            .map(AssistantItem::open_target)
            .unwrap_or(target));
    }

    let _relay_guard = ctx.relay_gate.lock().await;
    let _ = ctx.ensure_conversation().await?;
    let custom = ctx.custom_relay_configured().await?;
    let cloud = if custom {
        build_cloud_client(ctx).await?
    } else {
        ctx.ensure_registered_public_relay(cancel)
            .await?
            .ok_or_else(|| anyhow::anyhow!("文件助手连接尚未就绪，请稍后重试。"))?
            .create_dav_client()?
    };
    let identity = ctx.identity().await?;
    let shared_transport = build_shared_transport(ctx, &identity.conversation_id).await?;
    let ctx_tok = Arc::clone(ctx);
    let ctx_chg = Arc::clone(ctx);
    let hooks = AssistantSyncHooks {
        shared_transport,
        default_transport_route: Some(
            if custom { "webdav" } else { "public-relay" }.to_string(),
        ),
        item_token: Some(Arc::new(move |id| ctx_tok.item_token(id))),
        changed: Some(Arc::new(move |p| {
            ctx_chg.emit_assistant_changed(if p {
                "transfer.progress"
            } else {
                "transfer.changed"
            });
        })),
        ..Default::default()
    };
    let sync = AssistantSync::new(
        Arc::clone(&ctx.assistant_store),
        cloud,
        AssistantSyncLimits::default(),
        hooks,
    );
    let opened = sync.ensure_local(&identity, item_id, cancel).await?;
    ctx.note_assistant_relay_health(true, String::new());
    ctx.signal_assistant();
    ctx.emit_assistant_changed("open");
    Ok(opened)
}

// ---- Cloud provider account commands ----------------------------------------------------------

async fn cmd_cloud_accounts(
    ctx: &Arc<CloudContext>,
    command: &str,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<Value> {
    if command == "authorize.status" {
        if let Some(lookup) = read_str(args, "operationId") {
            let op = ctx
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cloud_authorizations
                .get(lookup)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("授权操作已结束，请重新添加网盘。"))?;
            return Ok(serde_json::to_value(op)?);
        }
    }
    if command == "authorize.cancel" {
        if let Some(cancelling) = read_str(args, "operationId") {
            let active_tok = ctx
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cloud_preparation_cancels
                .get(cancelling)
                .cloned();
            if let Some(tok) = active_tok {
                tok.cancel();
                let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(op) = st.cloud_authorizations.get_mut(cancelling) {
                    op.state = "cancelled".to_string();
                    op.authorization_url = None;
                    return Ok(serde_json::to_value(op.clone())?);
                }
            }
        }
    }

    let _gate = ctx.cloud_account_gate.lock().await;
    let mut accounts_state = ctx.ensure_cloud_accounts_loaded().await?;
    let required = |key: &str| -> Result<String> {
        read_str(args, key)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .ok_or_else(|| anyhow::anyhow!("缺少 {key}。"))
    };
    let lookup_op = |id: &str| -> Result<crate::models::CloudAuthorization> {
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cloud_authorizations
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("授权操作已结束，请重新添加网盘。"))
    };

    match command {
        "inspect" => {
            let native = args
                .get("nativeAuthorizationAvailable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return ctx.cloud_account_inspection(native).await;
        }
        "authorize.begin" => {
            let provider_id = required("providerId")?;
            let providers = default_cloud_providers(false);
            let provider = providers
                .into_iter()
                .find(|p| p.id == provider_id)
                .ok_or_else(|| anyhow::anyhow!("不支持该网盘。"))?;
            let account_id = read_str(args, "accountId").map(String::from);
            if let Some(ref aid) = account_id {
                if !accounts_state
                    .accounts
                    .iter()
                    .any(|a| &a.id == aid && a.provider_id == provider.id)
                {
                    bail!("重新登录的账号不存在或品牌不符。");
                }
            }
            let available = args
                .get("nativeAuthorizationAvailable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let op = crate::models::CloudAuthorization {
                operation_id: new_id_hex_32()?,
                provider_id: provider.id.clone(),
                account_id,
                state: if available { "waiting" } else { "blocked" }.to_string(),
                authorization_url: if available {
                    Some(
                        if provider.id == "quark" {
                            "https://pan.quark.cn/"
                        } else {
                            "https://api.oplist.org/"
                        }
                        .to_string(),
                    )
                } else {
                    None
                },
                error: if available {
                    None
                } else {
                    provider.unavailable_reason
                },
                recovery: Some("现有文件互传仍可使用自动方式；无需提供 Cookie、开发者令牌或管理员密码。".to_string()),
            };
            ctx.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cloud_authorizations
                .insert(op.operation_id.clone(), op.clone());
            ctx.emit_cloud_accounts_changed("authorization");
            return Ok(serde_json::to_value(op)?);
        }
        "authorize.complete" => {
            let op = lookup_op(&required("operationId")?)?;
            let credential = required("credential")?;
            let kind = required("credentialKind")?;
            let completed = complete_cloud_authorization(ctx, op, &credential, &kind, cancel).await?;
            return Ok(serde_json::to_value(completed)?);
        }
        "authorize.status" => {
            let op = lookup_op(&required("operationId")?)?;
            return Ok(serde_json::to_value(op)?);
        }
        "authorize.cancel" => {
            let mut op = lookup_op(&required("operationId")?)?;
            if op.state == "ready" {
                bail!("账号已连接；如需移除，请使用断开账号。");
            }
            op.state = "cancelled".to_string();
            op.authorization_url = None;
            ctx.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cloud_authorizations
                .insert(op.operation_id.clone(), op.clone());
            ctx.emit_cloud_accounts_changed("cancelled");
            return Ok(serde_json::to_value(op)?);
        }
        "default" => {
            let id = required("accountId")?;
            accounts_state = set_default_cloud_account(accounts_state, &id)?;
        }
        "pause" => {
            let id = required("accountId")?;
            let account = accounts_state
                .accounts
                .iter()
                .find(|a| a.id == id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("网盘账号不存在。"))?;
            let paused = args.get("paused").and_then(Value::as_bool).unwrap_or(true);
            let api = open_cloud_admin(ctx, cancel).await?;
            api.set_paused(account.storage_id, paused, cancel).await?;
            if !paused {
                api.prepare(&account.mount_path, &account.folder_id, cancel)
                    .await?;
            }
            for a in &mut accounts_state.accounts {
                if a.id == id {
                    a.status = if paused { "paused" } else { "ready" }.to_string();
                    a.error = None;
                    a.recovery = None;
                }
            }
        }
        "disconnect" => {
            let id = required("accountId")?;
            let account = accounts_state
                .accounts
                .iter()
                .find(|a| a.id == id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("网盘账号不存在。"))?;
            let api = open_cloud_admin(ctx, cancel).await?;
            api.unmount(account.storage_id, cancel).await?;
            ctx.delete_secret(&format!("cloud-account-{id}"))?;
            accounts_state.accounts.retain(|a| a.id != id);
            if accounts_state.preferences.default_account_id.as_deref() == Some(id.as_str()) {
                accounts_state.preferences.default_account_id = None;
            }
        }
        "folders" => {
            let id = required("accountId")?;
            let account = accounts_state
                .accounts
                .iter()
                .find(|a| a.id == id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("网盘账号不存在。"))?;
            let parent = read_str(args, "parentId").unwrap_or(&account.mount_path);
            let api = open_cloud_admin(ctx, cancel).await?;
            let folders = api.folders(&account.mount_path, parent, cancel).await?;
            return Ok(json!({
                "folders": folders,
                "available": true,
                "unavailableReason": Value::Null,
            }));
        }
        "directory" => {
            let id = required("accountId")?;
            let selected = accounts_state
                .accounts
                .iter()
                .find(|a| a.id == id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("网盘账号不存在。"))?;
            let folder = format!("{}/MPT-{}", required("folderId")?.trim_end_matches('/'), selected.id);
            let api = open_cloud_admin(ctx, cancel).await?;
            api.prepare(&selected.mount_path, &folder, cancel).await?;
            let rel_name = folder
                .strip_prefix(&selected.mount_path)
                .and_then(|s| s.strip_prefix('/'))
                .unwrap_or(&folder)
                .to_string();
            for a in &mut accounts_state.accounts {
                if a.id == id {
                    a.folder_id = folder.clone();
                    a.folder_name = rel_name.clone();
                }
            }
        }
        "preferences" => {
            let mode = required("mode")?;
            accounts_state.preferences = set_cloud_mode(accounts_state.preferences, &mode)?;
            if mode == "cloudOnly" {
                stop_non_cloud_attachments(ctx).await?;
            }
        }
        _ => bail!("未知网盘账号操作。"),
    }

    ctx.cloud_account_store.save(&accounts_state).await?;
    ctx.state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .cloud_accounts = accounts_state;
    ctx.signal_assistant();
    ctx.wake_cloud_payloads();
    ctx.emit_cloud_accounts_changed("accounts");
    ctx.cloud_account_inspection(false).await
}

async fn open_cloud_admin(
    ctx: &CloudContext,
    cancel: &CancellationToken,
) -> Result<OpenListCloudAccountClient> {
    let _op_guard = ctx.operations_gate.lock().await;
    let base_url = {
        let mut ol = ctx.openlist.lock().await;
        if let Some(initial) = ol.initialize_admin(cancel).await? {
            ctx.save_secret("openlist-admin", &initial)?;
        }
        if !ol.is_running() {
            ol.start("127.0.0.1", cancel).await?;
        }
        ctx.set_openlist_status_cache(true, ol.admin_url());
        ol.base_url()
    };
    let pw = ctx
        .secret("openlist-admin")?
        .ok_or_else(|| anyhow::anyhow!("本机网盘服务凭据不可用。"))?;
    let mut api = OpenListCloudAccountClient::new(Url::parse(&base_url)?, pw)?;
    api.login(cancel).await?;
    Ok(api)
}

async fn complete_cloud_authorization(
    ctx: &CloudContext,
    operation: crate::models::CloudAuthorization,
    credential: &str,
    kind: &str,
    cancel: &CancellationToken,
) -> Result<crate::models::CloudAuthorization> {
    if operation.state != "waiting" {
        bail!("授权操作已取消或结束，请重新登录。");
    }
    let expected_kind = if operation.provider_id == "quark" {
        "cookie"
    } else {
        "refreshToken"
    };
    if kind != expected_kind || credential.len() > 32768 || credential.chars().any(char::is_control) {
        bail!("授权返回内容无效，请重新登录。");
    }
    let prep = cancel.child_token();
    {
        let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cloud_preparation_cancels
            .insert(operation.operation_id.clone(), prep.clone());
        let mut preparing = operation.clone();
        preparing.state = "preparing".to_string();
        preparing.authorization_url = None;
        st.cloud_authorizations
            .insert(operation.operation_id.clone(), preparing);
    }
    ctx.emit_cloud_accounts_changed("preparing");

    let mut accounts_state = ctx.ensure_cloud_accounts_loaded().await?;
    let old = operation
        .account_id
        .as_deref()
        .and_then(|aid| accounts_state.accounts.iter().find(|a| a.id == aid))
        .cloned();
    let id = match old {
        Some(ref o) => o.id.clone(),
        None => new_id_hex_32()?,
    };
    let mount = format!("/mpt-account-{}", new_id_hex_32()?);
    let mut storage_id = 0i32;
    let previous_secret = ctx.secret(&format!("cloud-account-{id}"))?;
    let mut credential_saved = false;

    let res: Result<crate::models::CloudAuthorization> = async {
        let api = open_cloud_admin(ctx, &prep).await?;
        storage_id = api.mount(&operation.provider_id, credential, &mount, &prep).await?;
        let relative = match old {
            Some(ref o) => o
                .folder_id
                .strip_prefix(&o.mount_path)
                .and_then(|s| s.strip_prefix('/'))
                .unwrap_or(&o.folder_id)
                .to_string(),
            None => format!("MPT-{id}"),
        };
        let folder = format!("{mount}/{relative}");
        api.prepare(&mount, &folder, &prep).await?;
        ctx.save_secret(&format!("cloud-account-{id}"), credential)?;
        credential_saved = true;
        let display_name = old
            .as_ref()
            .map(|o| o.display_name.clone())
            .unwrap_or_else(|| {
                if operation.provider_id == "quark" {
                    "夸克网盘".to_string()
                } else {
                    "百度网盘".to_string()
                }
            });
        let account = crate::models::CloudAccount {
            id: id.clone(),
            provider_id: operation.provider_id.clone(),
            display_name,
            status: "ready".to_string(),
            folder_id: folder,
            folder_name: relative,
            storage_id,
            mount_path: mount.clone(),
            capacity: None,
            error: None,
            recovery: None,
        };
        accounts_state.accounts.retain(|a| a.id != id);
        accounts_state.accounts.push(account);
        if accounts_state.preferences.default_account_id.is_none() {
            accounts_state.preferences.default_account_id = Some(id.clone());
        }
        if prep.is_cancelled() {
            bail!("操作已取消。");
        }
        ctx.cloud_account_store.save(&accounts_state).await?;
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cloud_accounts = accounts_state.clone();
        if let Some(ref prev_acc) = old {
            if let Ok(mappings) = ctx.cloud_payload_store.read().await {
                for mut mapping in mappings {
                    if mapping.account_id == id && mapping.mount_path == prev_acc.mount_path {
                        let suffix = mapping
                            .object_path
                            .strip_prefix(&prev_acc.mount_path)
                            .unwrap_or(&mapping.object_path);
                        mapping.mount_path = mount.clone();
                        mapping.object_path = format!("{mount}{suffix}");
                        let _ = ctx.cloud_payload_store.save(mapping).await;
                    }
                }
            }
            let cleanup_tok = CancellationToken::new();
            let _ = api.unmount(prev_acc.storage_id, &cleanup_tok).await;
        }
        let mut ready = operation.clone();
        ready.account_id = Some(id.clone());
        ready.state = "ready".to_string();
        ready.authorization_url = None;
        ready.error = None;
        ready.recovery = None;
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cloud_authorizations
            .insert(ready.operation_id.clone(), ready.clone());
        Ok(ready)
    }
    .await;

    let final_op = match res {
        Ok(op) => op,
        Err(_) => {
            let committed_storage = ctx
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cloud_accounts
                .accounts
                .iter()
                .any(|a| a.storage_id == storage_id);
            if credential_saved && !committed_storage {
                if let Some(prev) = previous_secret {
                    let _ = ctx.save_secret(&format!("cloud-account-{id}"), &prev);
                } else {
                    let _ = ctx.delete_secret(&format!("cloud-account-{id}"));
                }
            }
            if storage_id > 0 && !committed_storage {
                let cleanup_tok = CancellationToken::new();
                if let Ok(api) = open_cloud_admin(ctx, &cleanup_tok).await {
                    let _ = api.unmount(storage_id, &cleanup_tok).await;
                }
            }
            let mut failed = operation.clone();
            failed.state = if prep.is_cancelled() {
                "cancelled"
            } else {
                "failed"
            }
            .to_string();
            failed.authorization_url = None;
            failed.error = Some("网盘授权或目录读写确认未完成，已有账号未被替换。".to_string());
            failed.recovery = Some("请重新登录，并检查网盘空间与网络后重试。".to_string());
            ctx.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cloud_authorizations
                .insert(failed.operation_id.clone(), failed.clone());
            failed
        }
    };

    ctx.state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .cloud_preparation_cancels
        .remove(&operation.operation_id);
    ctx.emit_cloud_accounts_changed("authorization");
    ctx.wake_cloud_payloads();
    Ok(final_op)
}

async fn stop_non_cloud_attachments(ctx: &CloudContext) -> Result<()> {
    let device_id = ctx.setting_string("deviceId").await?;
    let state = ctx.assistant_store.load().await?;
    for item in &state.items {
        if item.sender_device_id == device_id && item.kind != AssistantItemKind::Text {
            ctx.cancel_item_token(&item.id);
        }
    }
    ctx.assistant_store
        .mutate(|current| {
            for item in &mut current.items {
                if item.sender_device_id == device_id
                    && item.kind != AssistantItemKind::Text
                    && matches!(
                        item.state,
                        AssistantItemState::Queued
                            | AssistantItemState::Sending
                            | AssistantItemState::Failed
                    )
                {
                    item.state = AssistantItemState::Queued;
                    item.error = Some(CLOUD_PENDING_REASON.to_string());
                }
            }
        })
        .await?;
    ctx.emit_assistant_changed("cloud-policy");
    Ok(())
}

// ---- Assistant public room commands -----------------------------------------------------------

async fn ensure_public_authorization(ctx: &CloudContext, cancel: &CancellationToken) -> Result<()> {
    {
        if ctx.state.lock().unwrap_or_else(|e| e.into_inner()).linked != "public-pending" {
            return Ok(());
        }
    }
    let _guard = ctx.public_enrollment_gate.lock().await;
    {
        if ctx.state.lock().unwrap_or_else(|e| e.into_inner()).linked != "public-pending" {
            return Ok(());
        }
    }
    let base = ctx.public_relay_base()?;
    let device_id = ctx.setting_string("deviceId").await?;
    match request_public_room_authorization(&base, &device_id, cancel).await {
        Ok((room, token)) => {
            ctx.save_secret("conversation-key", &token)?;
            ctx.save_secret("conversation-id", &room)?;
            ctx.save_secret("conversation-linked", "public")?;
            {
                let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                st.conversation_id = room;
                st.conversation_key = token;
                st.linked = "public".to_string();
                st.public_room_error.clear();
                st.relay_revision = -1;
            }
            ctx.reset_public_relay();
            let identity = ctx.identity().await?;
            let _ = ctx.assistant_store.configure(identity).await?;
            ctx.emit_assistant_changed("public.authorized");
            Ok(())
        }
        Err(err) => {
            if let Some(ru) = err.downcast_ref::<RelayUnavailableError>() {
                if ru.status == StatusCode::FORBIDDEN {
                    ctx.save_secret("conversation-linked", "public-denied")?;
                    let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.linked = "public-denied".to_string();
                    st.public_room_error = ru.message.clone();
                } else {
                    ctx.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .public_room_error = ru.message.clone();
                }
            } else if !cancel.is_cancelled() {
                let msg = err.to_string();
                ctx.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .public_room_error = msg;
            }
            ctx.emit_assistant_changed("public.authorization-failed");
            Err(err)
        }
    }
}

async fn public_room_action(
    ctx: &CloudContext,
    action: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    let _relay_guard = ctx.relay_gate.lock().await;
    let _ = ctx.load_conversation_secrets_readonly().await?;
    match action {
        "join" => {
            let (is_public, is_pending, linked, auth_err) = {
                let st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    st.linked == "public",
                    matches!(st.linked.as_str(), "public-pending" | "public-denied"),
                    st.linked.clone(),
                    st.relay_auth_error.clone(),
                )
            };
            if is_public && auth_err.is_empty() {
                return Ok(json!({ "joined": true }));
            }
            if !is_public && !is_pending && linked != "public-left" {
                let (cid, key, prev_linked) = ctx.ensure_conversation().await?;
                ctx.save_secret("private-conversation-id", &cid)?;
                ctx.save_secret("private-conversation-key", &key)?;
                ctx.save_secret("private-conversation-linked", &prev_linked)?;
            }
            {
                let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                st.linked = "public-pending".to_string();
                st.public_room_error.clear();
            }
            ctx.save_secret("conversation-linked", "public-pending")?;
            ensure_public_authorization(ctx, cancel).await?;
        }
        "private" => {
            let room = ctx
                .secret("private-conversation-id")?
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("没有原私人共享会话。"))?;
            let key = ctx
                .secret("private-conversation-key")?
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("没有原私人共享会话。"))?;
            let prev_linked = ctx.secret("private-conversation-linked")?.unwrap_or_default();
            ctx.save_secret("conversation-id", &room)?;
            ctx.save_secret("conversation-key", &key)?;
            ctx.save_secret("conversation-linked", &prev_linked)?;
            {
                let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                st.conversation_id = room;
                st.conversation_key = key;
                st.linked = prev_linked;
                st.public_room_error.clear();
            }
            let identity = ctx.identity().await?;
            let _ = ctx.assistant_store.configure(identity).await?;
        }
        "leave" => {
            ctx.state.lock().unwrap_or_else(|e| e.into_inner()).linked = "public-left".to_string();
            ctx.save_secret("conversation-linked", "public-left")?;
        }
        _ => bail!("未知公屏操作：{action}。"),
    }
    ctx.reset_public_relay();
    ctx.state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .relay_revision = -1;
    ctx.interrupt_receive_poll();
    ctx.emit_assistant_changed(&format!("public.{action}"));
    ctx.signal_assistant();
    let joined = ctx.state.lock().unwrap_or_else(|e| e.into_inner()).linked == "public";
    Ok(json!({ "joined": joined }))
}

// ---- Assistant cloud & relay commands ---------------------------------------------------------

async fn assistant_inspect_json(ctx: &CloudContext) -> Result<Value> {
    let device_id = ctx.setting_string("deviceId").await?;
    let _ = ctx.load_conversation_secrets_readonly().await?;
    ctx.ensure_own_devices_loaded(&device_id).await;
    let state = ctx.assistant_store.snapshot().await?;
    let mut sorted_items = state.items.clone();
    sorted_items.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    sorted_items.truncate(200);
    let mut items_json = Vec::with_capacity(sorted_items.len());
    for item in &sorted_items {
        let mut val = serde_json::to_value(item)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "conversationKey".to_string(),
                json!(item.conversation_key(&device_id)),
            );
        }
        items_json.push(val);
    }
    let own = ctx.own_devices_active();
    let mut members = Vec::with_capacity(own.len());
    for d in &own {
        let is_paired = ctx.find_peer(&d.device_id).await.is_some();
        members.push(json!({
            "id": d.device_id,
            "name": d.name,
            "address": d.address,
            "canPrivateMessage": is_paired,
            "requiresPairing": !is_paired,
        }));
    }
    let has_private = ctx
        .secret("private-conversation-id")?
        .is_some_and(|s| !s.is_empty());
    let (cid, linked, pub_err, auth_err) = {
        let st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            st.conversation_id.clone(),
            st.linked.clone(),
            st.public_room_error.clone(),
            st.relay_auth_error.clone(),
        )
    };
    let public_room_state = if linked.starts_with("public") {
        linked.as_str()
    } else {
        "private"
    };
    let authorization_error = if !pub_err.is_empty() { pub_err } else { auth_err };
    let custom = ctx.custom_relay_configured().await?;
    let receiving = ctx.receiving_enabled.load(std::sync::atomic::Ordering::SeqCst);
    let listen_address = ctx.setting_string("listenAddress").await?;
    Ok(json!({
        "identity": {
            "id": device_id,
            "name": ctx.device_name(),
            "linked": ctx.is_linked(),
            "linkState": ctx.link_state(),
            "hasPrivateConversation": has_private,
            "publicRoomState": public_room_state,
            "authorizationError": authorization_error,
            "ownDevices": own.len(),
            "conversationId": cid,
            "conversationKey": if cid.is_empty() { Value::Null } else { json!(format!("shared:{cid}")) },
        },
        "items": items_json,
        "members": members,
        "pendingRequests": [],
        "relay": ctx.relay_json().await?,
        "inbox": ctx.inbox_json().await?,
        "receiving": receiving,
        "receivingDetails": {
            "enabled": receiving,
            "engine": "public-relay",
            "publicRelay": !custom,
            "tailnetListener": false,
            "address": listen_address,
            "port": crate::validation::TRANSFER_PORT,
            "pendingRequests": 0,
            "discoverable": false,
            "note": "",
            "syncSeconds": if receiving { Value::from(OFFLINE_RECEIVE_SYNC_SECONDS) } else { Value::Null },
        }
    }))
}

async fn cmd_assistant_inspect(ctx: &CloudContext) -> Result<Value> {
    assistant_inspect_json(ctx).await
}

async fn cmd_assistant_send(ctx: &CloudContext, args: &Value) -> Result<Value> {
    let (cid, _key, linked) = ctx.ensure_conversation().await?;
    let device_id = ctx.setting_string("deviceId").await?;
    let mut target = read_str(args, "targetDeviceId").unwrap_or("").to_string();
    if target.is_empty()
        && matches!(
            linked.as_str(),
            "public-pending" | "public-denied" | "public-left"
        )
    {
        bail!("请先完成公屏授权，再发送消息。");
    }
    if let Some(key_node) = args.get("conversationKey") {
        let key_str = key_node
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("设置项 conversationKey 需要文本值或 null。"))?;
        let valid_key = validate_conversation_key(key_str)?;
        if valid_key == crate::models::CONVERSATION_HISTORY {
            bail!("历史记录只读，请选择接收会话后转发。");
        }
        let resolved_target = valid_key.strip_prefix("device:").unwrap_or("");
        if resolved_target.is_empty() && valid_key != format!("shared:{cid}") {
            bail!("当前未连接这个共享会话，请先重新连接。");
        }
        if !target.is_empty() && target != resolved_target {
            bail!("接收设备与会话不一致。");
        }
        target = resolved_target.to_string();
    }
    if !target.is_empty() && target == device_id {
        target.clear();
    }
    if !target.is_empty() {
        validate_device_id(&target)?;
        if ctx.find_peer(&target).await.is_none() {
            bail!("请先与这台设备配对，再发送私聊消息。共享成员身份不会授予私聊投递权限。");
        }
    }
    let text = read_str(args, "text");
    let paths = parse_batch_paths(args)?;
    if text.is_none_or(str::is_empty) && paths.is_empty() {
        bail!("请输入文字或选择要发送的文件。");
    }
    if let Some(t) = text {
        if t.chars().count() > MAX_TEXT_CHARACTERS {
            bail!("文字太长了。");
        }
    }
    for p in &paths {
        let meta = tokio::fs::metadata(p)
            .await
            .map_err(|_| anyhow::anyhow!("找不到文件：{}。", display_file_name(p)))?;
        if meta.len() as i64 > MAX_PAYLOAD_BYTES {
            bail!("文件太大：{}。", display_file_name(p));
        }
    }
    let identity = ctx.identity().await?;
    let target_opt = if target.is_empty() {
        None
    } else {
        Some(target.as_str())
    };
    let created = ctx
        .assistant_store
        .enqueue(&identity, text.filter(|s| !s.is_empty()), &paths, target_opt)
        .await?;
    if ctx.cloud_only().await? {
        let ids: HashSet<String> = created.iter().map(|i| i.id.clone()).collect();
        ctx.assistant_store
            .mutate(|s| {
                for item in &mut s.items {
                    if ids.contains(&item.id) && item.kind != AssistantItemKind::Text {
                        item.error = Some(CLOUD_PENDING_REASON.to_string());
                    }
                }
            })
            .await?;
    }
    let item_ids: Vec<String> = created.into_iter().map(|i| i.id).collect();
    if !item_ids.is_empty() {
        ctx.emit_assistant_changed("send");
        ctx.signal_assistant();
    }
    Ok(json!({
        "accepted": !item_ids.is_empty(),
        "itemIds": item_ids,
        "targetDeviceId": target_opt,
    }))
}

async fn run_relay_pass(
    ctx: &Arc<CloudContext>,
    cancel: &CancellationToken,
) -> Result<(crate::assistant_sync::AssistantSyncResult, String)> {
    let _relay_guard = ctx.relay_gate.lock().await;
    let _ = ctx.ensure_conversation().await?;
    ensure_public_authorization(ctx, cancel).await?;
    let identity = ctx.identity().await?;
    let custom = ctx.custom_relay_configured().await?;

    let client = if custom {
        match build_cloud_client(ctx).await {
            Ok(c) => c,
            Err(e) => {
                let msg = redact_secrets(&e.to_string());
                ctx.note_assistant_relay_health(false, msg.clone());
                return Ok((empty_sync_result(), msg));
            }
        }
    } else {
        match ctx.ensure_registered_public_relay(cancel).await {
            Ok(Some(pub_client)) => pub_client.create_dav_client()?,
            Ok(None) => {
                let err = ctx
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .relay_auth_error
                    .clone();
                return Ok((empty_sync_result(), err));
            }
            Err(e) => {
                let msg = redact_secrets(&e.to_string());
                ctx.note_assistant_relay_health(false, msg.clone());
                return Ok((empty_sync_result(), msg));
            }
        }
    };

    let shared_transport = build_shared_transport(ctx, &identity.conversation_id).await?;
    let is_cloud_only = ctx.cloud_only().await?;
    let has_default_cloud = ctx.default_cloud_account().await?.is_some();
    let cid_filter = identity.conversation_id.clone();
    let receipt_scan_since = if !custom {
        let ticks = ctx
            .relay_receipt_scan_monotonic
            .load(std::sync::atomic::Ordering::SeqCst);
        if ticks > 0 {
            let secs = ticks.div_euclid(1_000_000);
            let micros = ticks.rem_euclid(1_000_000) as u32;
            chrono::DateTime::from_timestamp(secs, micros * 1_000)
        } else {
            None
        }
    } else {
        None
    };
    let ctx_tok = Arc::clone(ctx);
    let ctx_chg = Arc::clone(ctx);
    let ctx_pub = Arc::clone(ctx);
    let id_pub = identity.clone();
    let ctx_dl = Arc::clone(ctx);
    let ctx_route = Arc::clone(ctx);
    let ctx_exp = Arc::clone(ctx);
    let pub_base = ctx.public_relay_base().ok();
    let conv_key = ctx
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .conversation_key
        .clone();

    let hooks = AssistantSyncHooks {
        shared_transport,
        default_transport_route: Some(
            if custom { "webdav" } else { "public-relay" }.to_string(),
        ),
        receipt_scan_since,
        item_token: Some(Arc::new(move |id| ctx_tok.item_token(id))),
        changed: Some(Arc::new(move |progress| {
            ctx_chg.emit_assistant_changed(if progress {
                "transfer.progress"
            } else {
                "transfer.changed"
            });
        })),
        publish_filter: Some(Arc::new(move |item| {
            (!is_cloud_only || item.kind == AssistantItemKind::Text || has_default_cloud)
                && item.target_device_id.is_none()
                && item.is_shared_for(&cid_filter)
        })),
        cloud_publisher: Some(Arc::new(move |msg, payload, ct| {
            let ctx_i = Arc::clone(&ctx_pub);
            let id_i = id_pub.clone();
            Box::pin(async move { publish_cloud_attachment(&ctx_i, &id_i, msg, payload, &ct).await })
        })),
        cloud_downloader: if custom {
            None
        } else {
            Some(Arc::new(move |msg, dir, progress, ct| {
                let ctx_i = Arc::clone(&ctx_dl);
                Box::pin(async move {
                    download_cloud_share(&ctx_i, &msg, &dir, Some(progress), &ct).await
                })
            }))
        },
        incoming_transport_route: if custom {
            None
        } else {
            let cid_r = identity.conversation_id.clone();
            let key_r = conv_key.clone();
            let base_r = pub_base.clone();
            Some(Arc::new(move |msg, ct| {
                let cid_i = cid_r.clone();
                let key_i = key_r.clone();
                let base_i = base_r.clone();
                let _ = &ctx_route;
                Box::pin(async move {
                    let Ok(relay) = CloudRelayClient::new(&cid_i, &key_i, base_i) else {
                        return None;
                    };
                    relay.read_payload_route(&msg, &ct).await
                })
            }))
        },
        on_file_downloaded: Some(Arc::new(move |item, path, _ct| {
            let ctx_i = Arc::clone(&ctx_exp);
            Box::pin(async move {
                if item.kind == AssistantItemKind::Text {
                    return None;
                }
                match publish_downloaded_to_host(&ctx_i, &path).await {
                    Ok(exported) => {
                        if exported.is_some() && item.kind != AssistantItemKind::Image {
                            let _ = tokio::fs::remove_file(&path).await;
                            exported
                        } else {
                            None
                        }
                    }
                    Err(_) => None,
                }
            })
        })),
    };

    let sync = AssistantSync::new(
        Arc::clone(&ctx.assistant_store),
        client,
        AssistantSyncLimits::default(),
        hooks,
    );
    match sync.sync(&identity, cancel).await {
        Ok(result) => {
            for proof in &result.verified {
                if !proof.device_id.is_empty() && proof.device_id != identity.device_id {
                    let _ = ctx
                        .confirm_own_device(&proof.device_id, &proof.name, "")
                        .await;
                }
            }
            let err = if result.retry_after.is_some() {
                let msg = if !result.message.is_empty() {
                    result.message.clone()
                } else {
                    "文件助手连接暂时不可用，稍后会自动重试。".to_string()
                };
                ctx.note_assistant_relay_health(false, msg.clone());
                msg
            } else {
                ctx.note_assistant_relay_health(true, String::new());
                String::new()
            };
            let latest = ctx.assistant_store.load().await?;
            ctx.prune_item_tokens(&latest);
            apply_user_intents(ctx).await;
            Ok((result, err))
        }
        Err(err) => {
            let msg = format!("连接文件助手失败：{}", redact_secrets(&err.to_string()));
            ctx.note_assistant_relay_health(false, msg.clone());
            apply_user_intents(ctx).await;
            Ok((empty_sync_result(), redact_secrets(&err.to_string())))
        }
    }
}

fn empty_sync_result() -> crate::assistant_sync::AssistantSyncResult {
    crate::assistant_sync::AssistantSyncResult {
        published: 0,
        failed: 0,
        received: 0,
        downloaded: 0,
        receipts_written: 0,
        receipts_read: 0,
        receipts_checked: 0,
        has_more: false,
        message: String::new(),
        retry_after: None,
        verified: Vec::new(),
    }
}

async fn cmd_assistant_sync(ctx: &Arc<CloudContext>, cancel: &CancellationToken) -> Result<Value> {
    ctx.advance_receipt_scan();
    let (relay, relay_error) = run_relay_pass(ctx, cancel).await?;
    if relay.has_more {
        ctx.relay_signal.notify_one();
    }
    let has_intents = !ctx
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .user_intents
        .is_empty();
    let mut answer = assistant_inspect_json(ctx).await?;
    if let Some(obj) = answer.as_object_mut() {
        obj.insert(
            "sync".to_string(),
            json!({
                "published": relay.published,
                "failed": relay.failed,
                "received": relay.received,
                "downloaded": relay.downloaded,
                "receiptsWritten": relay.receipts_written,
                "receiptsRead": relay.receipts_read,
                "directDelivered": 0,
                "directPending": 0,
                "hasMore": relay.has_more || has_intents,
                "message": if !relay_error.is_empty() { relay_error } else { relay.message },
            }),
        );
    }
    ctx.emit_assistant_changed("sync");
    Ok(answer)
}

async fn cmd_assistant_retry(
    ctx: &Arc<CloudContext>,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<Value> {
    let item_id = required_item_id(args)?;
    let device_id = ctx.setting_string("deviceId").await?;
    let candidate = ctx.assistant_store.snapshot().await?.find(&item_id).cloned();
    if let Some(ref item) = candidate {
        if item.sender_device_id != device_id
            && item.kind != AssistantItemKind::Text
            && item.state != AssistantItemState::Cancelled
            && !item.has_local_content()
        {
            let _ = cmd_assistant_open(ctx, args, cancel).await?;
            let state_str = ctx
                .assistant_store
                .load()
                .await?
                .find(&item_id)
                .map(|i| i.state.as_str())
                .unwrap_or("");
            return Ok(json!({ "itemId": item_id, "retried": true, "state": state_str }));
        }
    }
    let mut retried = false;
    let mut retry_state = AssistantItemState::Queued;
    let updated = ctx
        .assistant_store
        .mutate(|s| {
            if let Some(item) = s.find_mut(&item_id) {
                let eligible = item.state == AssistantItemState::Failed
                    || (item.state == AssistantItemState::Available
                        && item.kind != AssistantItemKind::Text
                        && !item.has_local_content());
                if eligible {
                    retry_state = if item.sender_device_id == device_id {
                        AssistantItemState::Queued
                    } else {
                        AssistantItemState::Stored
                    };
                    item.state = retry_state;
                    item.error = None;
                    retried = true;
                }
            }
        })
        .await?;
    if retried {
        if let Some(item) = updated.find(&item_id) {
            if item.sender_device_id != device_id
                && item.provenance.as_deref() == Some(PROVENANCE_PAIRED_INBOX)
            {
                restore_inbox_attachment(ctx, item, cancel).await?;
                let st = ctx
                    .assistant_store
                    .load()
                    .await?
                    .find(&item_id)
                    .map(|i| i.state.as_str())
                    .unwrap_or("");
                return Ok(json!({ "itemId": item_id, "retried": true, "state": st }));
            }
        }
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .user_intents
            .insert(item_id.clone(), retry_state);
        ctx.emit_assistant_changed("retry");
        ctx.signal_assistant();
    }
    let st = updated
        .find(&item_id)
        .map(|i| i.state.as_str())
        .unwrap_or("");
    Ok(json!({ "itemId": item_id, "retried": retried, "state": st }))
}

async fn cmd_assistant_cancel(ctx: &CloudContext, args: &Value) -> Result<Value> {
    let item_id = required_item_id(args)?;
    ctx.cancel_item_token(&item_id);
    let mut cancelled = false;
    ctx.assistant_store
        .mutate(|s| {
            cancelled = s.try_cancel(&item_id);
        })
        .await?;
    if cancelled {
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .user_intents
            .insert(item_id.clone(), AssistantItemState::Cancelled);
    }
    ctx.emit_assistant_changed("cancel");
    Ok(json!({ "itemId": item_id, "cancelled": cancelled }))
}

async fn cmd_assistant_open(
    ctx: &Arc<CloudContext>,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<Value> {
    let item_id = required_item_id(args)?;
    let device_id = ctx.setting_string("deviceId").await?;
    let state = ctx.assistant_store.load().await?;
    let item = state
        .find(&item_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("未找到该条目。"))?;
    let target = item.open_target();
    if !target.needs_download {
        return Ok(json!({
            "itemId": item_id,
            "path": target.path,
            "text": target.text,
            "needsDownload": false,
        }));
    }
    if item.kind == AssistantItemKind::Text {
        bail!("这条消息没有可打开的内容。");
    }
    if (item.provenance.as_deref() == Some(PROVENANCE_PAIRED_INBOX)
        || item.target_device_id.as_deref() == Some(device_id.as_str()))
        && item.sender_device_id != device_id
    {
        restore_inbox_attachment(ctx, &item, cancel).await?;
        let refreshed = ctx.assistant_store.load().await?;
        let opened = refreshed.find(&item_id).unwrap().open_target();
        return Ok(json!({
            "itemId": item_id,
            "path": opened.path,
            "text": opened.text,
            "needsDownload": opened.needs_download,
        }));
    }

    let _relay_guard = ctx.relay_gate.lock().await;
    let _ = ctx.ensure_conversation().await?;
    let custom = ctx.custom_relay_configured().await?;
    let cloud = if custom {
        build_cloud_client(ctx).await?
    } else {
        ctx.ensure_registered_public_relay(cancel)
            .await?
            .ok_or_else(|| anyhow::anyhow!("文件助手连接尚未就绪，请稍后重试。"))?
            .create_dav_client()?
    };
    let identity = ctx.identity().await?;
    let shared_transport = build_shared_transport(ctx, &identity.conversation_id).await?;
    let ctx_tok = Arc::clone(ctx);
    let ctx_chg = Arc::clone(ctx);
    let hooks = AssistantSyncHooks {
        shared_transport,
        default_transport_route: Some(
            if custom { "webdav" } else { "public-relay" }.to_string(),
        ),
        item_token: Some(Arc::new(move |id| ctx_tok.item_token(id))),
        changed: Some(Arc::new(move |p| {
            ctx_chg.emit_assistant_changed(if p {
                "transfer.progress"
            } else {
                "transfer.changed"
            });
        })),
        ..Default::default()
    };
    let sync = AssistantSync::new(
        Arc::clone(&ctx.assistant_store),
        cloud,
        AssistantSyncLimits::default(),
        hooks,
    );
    let opened = sync.ensure_local(&identity, &item_id, cancel).await?;
    ctx.note_assistant_relay_health(true, String::new());
    ctx.signal_assistant();
    ctx.emit_assistant_changed("open");
    Ok(json!({
        "itemId": item_id,
        "path": opened.path,
        "text": opened.text,
        "needsDownload": opened.needs_download,
    }))
}

async fn cmd_assistant_storage_clean(ctx: &CloudContext, args: &Value) -> Result<Value> {
    let arr = args
        .get("itemIds")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("请选择要清理的文件。"))?;
    let mut ids = Vec::with_capacity(arr.len());
    for v in arr {
        let s = v
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("条目编号无效。"))?;
        ids.push(s.to_string());
    }
    let _guard = ctx.inbox_item_gate.lock().await;
    let res = ctx.assistant_store.clean_storage(&ids).await?;
    ctx.emit_assistant_changed("storage.cleaned");
    Ok(serde_json::to_value(res)?)
}

async fn cmd_assistant_prefs_inspect(ctx: &CloudContext) -> Result<Value> {
    let state = ctx.assistant_store.load().await?;
    preferences_json(ctx, &state, &[]).await
}

async fn cmd_assistant_prefs_update(ctx: &CloudContext, args: &Value) -> Result<Value> {
    let obj = args
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("参数必须是对象。"))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "draftText"
                | "attachmentPaths"
                | "targetDeviceId"
                | "conversationKey"
                | "scrollOffset"
                | "lastReadAt"
        ) {
            bail!("不支持设置项：{key}。");
        }
    }
    let explicit_key = match obj.get("conversationKey") {
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("会话标识不能为空。"))?;
            Some(validate_conversation_key(s)?)
        }
        None => None,
    };
    let identity = ctx.identity().await?;
    let mut missing_from_update = Vec::new();
    let (state, _changed) = ctx
        .assistant_store
        .mutate_if_changed(|current| {
            let active_key = current
                .active_conversation_key
                .clone()
                .unwrap_or_else(|| {
                    crate::models::AssistantState::draft_key_for(
                        &identity,
                        current.preferences.as_ref(),
                    )
                });
            let mut key = explicit_key.clone().unwrap_or_else(|| active_key.clone());
            let mut candidate = if explicit_key.is_none() {
                current.preferences.clone().unwrap_or_default()
            } else {
                current.drafts.get(&key).cloned().unwrap_or_else(|| {
                    AssistantPreferences {
                        target_device_id: key.strip_prefix("device:").map(String::from),
                        ..Default::default()
                    }
                })
            };
            if let Some(node) = obj.get("draftText") {
                candidate.draft_text = if node.is_null() {
                    None
                } else {
                    let s = node
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("设置项 draftText 需要文本值或 null。"))?;
                    validate_draft_text(s)?
                };
            }
            if let Some(node) = obj.get("attachmentPaths") {
                if node.is_null() {
                    candidate.attachment_paths.clear();
                } else {
                    let arr = node.as_array().ok_or_else(|| {
                        anyhow::anyhow!("设置项 attachmentPaths 需要路径数组或 null。")
                    })?;
                    let mut usable = Vec::new();
                    let mut seen = Vec::new();
                    for item in arr {
                        if item.is_null() {
                            continue;
                        }
                        let p = item.as_str().ok_or_else(|| {
                            anyhow::anyhow!("设置项 attachmentPaths 需要路径数组或 null。")
                        })?;
                        if p.trim().is_empty() {
                            continue;
                        }
                        if !is_absolute_path(p) {
                            bail!("附件路径必须是绝对路径。");
                        }
                        if seen.iter().any(|s: &String| crate::models::same_path(s, p)) {
                            continue;
                        }
                        seen.push(p.to_string());
                        if Path::new(p).exists() {
                            usable.push(p.to_string());
                        } else {
                            missing_from_update.push(p.to_string());
                        }
                    }
                    if seen.len() > crate::validation::MAX_ATTACHMENT_PATHS {
                        bail!("待发送附件最多 {} 个。", crate::validation::MAX_ATTACHMENT_PATHS);
                    }
                    candidate.attachment_paths = usable;
                }
            }
            if let Some(node) = obj.get("targetDeviceId") {
                let target = if node.is_null() {
                    None
                } else {
                    let s = node.as_str().ok_or_else(|| {
                        anyhow::anyhow!("设置项 targetDeviceId 需要文本值或 null。")
                    })?;
                    if s.is_empty() {
                        None
                    } else {
                        Some(validate_device_id(s)?)
                    }
                };
                candidate.target_device_id = if target.as_deref() == Some(identity.device_id.as_str()) {
                    None
                } else {
                    target
                };
            }
            if explicit_key.is_some() {
                let expected_target = key.strip_prefix("device:");
                if candidate.target_device_id.as_deref() != expected_target {
                    bail!("草稿接收设备与会话不一致。");
                }
            } else {
                key = crate::models::AssistantState::draft_key_for(&identity, Some(&candidate));
            }
            if let Some(node) = obj.get("scrollOffset") {
                let num = node
                    .as_f64()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .ok_or_else(|| anyhow::anyhow!("滚动位置必须是非负有限数值。"))?;
                candidate.scroll_offset = num;
            }
            if let Some(node) = obj.get("lastReadAt") {
                candidate.last_read_at = if node.is_null() {
                    None
                } else {
                    let s = node
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("设置项 lastReadAt 需要文本值或 null。"))?;
                    Some(
                        parse_iso_timestamp(s)
                            .ok_or_else(|| anyhow::anyhow!("已读时间格式无效。"))?,
                    )
                };
            }
            let previous = current.drafts.get(&key);
            let cmp = previous.or(current.preferences.as_ref());
            if active_key == key && cmp.is_some_and(|p| p.same_value(&candidate)) {
                return Ok(false);
            }
            if previous.is_some_and(|p| p.same_value(&candidate)) {
                candidate.saved_at = previous.and_then(|p| p.saved_at);
            } else {
                candidate.saved_at = Some(Utc::now());
            }
            current.drafts.insert(key.clone(), candidate.clone());
            current.active_conversation_key = Some(key);
            current.preferences = Some(candidate);
            Ok(true)
        })
        .await?;
    preferences_json(ctx, &state, &missing_from_update).await
}

async fn preferences_json(
    ctx: &CloudContext,
    state: &crate::models::AssistantState,
    missing_from_update: &[String],
) -> Result<Value> {
    let identity = ctx.identity().await?;
    let active_key = state
        .active_conversation_key
        .clone()
        .unwrap_or_else(|| {
            crate::models::AssistantState::draft_key_for(&identity, state.preferences.as_ref())
        });
    let mut result = draft_json(
        ctx,
        state.preferences.as_ref(),
        missing_from_update,
        &identity.device_id,
    )
    .await;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("conversationKey".to_string(), json!(active_key));
        let mut drafts = Map::new();
        for (k, v) in &state.drafts {
            let missing = if k == &active_key {
                missing_from_update
            } else {
                &[]
            };
            drafts.insert(
                k.clone(),
                draft_json(ctx, Some(v), missing, &identity.device_id).await,
            );
        }
        if !drafts.contains_key(&active_key) {
            drafts.insert(active_key, Value::Object(obj.clone()));
        }
        obj.insert("drafts".to_string(), Value::Object(drafts));
    }
    Ok(result)
}

async fn draft_json(
    ctx: &CloudContext,
    prefs: Option<&AssistantPreferences>,
    missing_from_update: &[String],
    local_device_id: &str,
) -> Value {
    let mut usable = Vec::new();
    let mut missing = Vec::new();
    let mut seen_missing: Vec<String> = Vec::new();
    let mut seen_usable: Vec<String> = Vec::new();
    for p in missing_from_update {
        if !seen_missing.iter().any(|s| crate::models::same_path(s, p)) {
            seen_missing.push(p.clone());
            missing.push(json!({ "path": p, "name": display_file_name(p) }));
        }
    }
    if let Some(pr) = prefs {
        for p in &pr.attachment_paths {
            if seen_usable.iter().any(|s| crate::models::same_path(s, p)) {
                continue;
            }
            seen_usable.push(p.clone());
            if Path::new(p).exists() {
                usable.push(p.clone());
            } else if !seen_missing.iter().any(|s| crate::models::same_path(s, p)) {
                seen_missing.push(p.clone());
                missing.push(json!({ "path": p, "name": display_file_name(p) }));
            }
        }
    }
    let target = prefs.and_then(|p| p.target_device_id.as_deref());
    let (target_name, target_usable) = match target {
        None | Some("") => (SELF_TARGET_NAME.to_string(), true),
        Some(t) if t == local_device_id => (SELF_TARGET_NAME.to_string(), true),
        Some(t) => {
            if let Some(own) = ctx.own_devices_active().into_iter().find(|d| d.device_id == t) {
                let paired = ctx.find_peer(t).await.is_some();
                let name = if own.name.is_empty() { t.to_string() } else { own.name };
                (name, paired)
            } else if let Some(peer) = ctx.find_peer(t).await {
                let name = peer
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(t)
                    .to_string();
                (name, true)
            } else {
                (String::new(), false)
            }
        }
    };
    json!({
        "draftText": prefs.and_then(|p| p.draft_text.clone()),
        "attachmentPaths": usable,
        "missingAttachments": missing,
        "targetDeviceId": target,
        "targetName": target_name,
        "targetUsable": target_usable,
        "savedAt": prefs.and_then(|p| p.saved_at).map(format_rfc3339_o),
        "scrollOffset": prefs.map(|p| p.scroll_offset).unwrap_or(0.0),
        "lastReadAt": prefs.and_then(|p| p.last_read_at).map(format_rfc3339_o),
    })
}

async fn cmd_assistant_link_export(ctx: &CloudContext) -> Result<Value> {
    let (cid, key, linked) = ctx.ensure_conversation().await?;
    if linked.starts_with("public") {
        bail!("公屏请在每台设备上直接申请授权，无需分享连接码。");
    }
    let address = ctx.setting_string("listenAddress").await?;
    let mut cloud = String::new();
    if ctx.custom_relay_configured().await? {
        if let Some(pw) = ctx.secret("password")? {
            if !pw.is_empty() {
                cloud = CloudConnection {
                    url: ctx.setting_string("webDavUrl").await?,
                    username: ctx.setting_string("username").await?,
                    password: pw,
                }
                .encode()?;
            }
        }
    }
    let device_id = ctx.setting_string("deviceId").await?;
    let payload = LinkCodePayload {
        version: 1,
        conversation_id: cid,
        key,
        device_id,
        name: ctx.device_name(),
        address: address.clone(),
        port: crate::validation::TRANSFER_PORT,
        platform: ctx.platform_name().to_string(),
        cloud: if cloud.is_empty() { None } else { Some(cloud.clone()) },
    };
    let code = payload.encode()?;
    if linked.is_empty() {
        ctx.state.lock().unwrap_or_else(|e| e.into_inner()).linked = "waiting".to_string();
        ctx.save_secret("conversation-linked", "waiting")?;
    }
    Ok(json!({
        "code": code,
        "name": ctx.device_name(),
        "address": address,
        "relayIncluded": !cloud.is_empty(),
        "linked": ctx.is_linked(),
        "linkState": ctx.link_state(),
    }))
}

fn cmd_assistant_link_preview(args: &Value) -> Result<Value> {
    let code = read_str(args, "code").unwrap_or("");
    let payload = LinkCodePayload::decode(code)?;
    Ok(json!({
        "name": payload.name,
        "deviceId": payload.device_id,
        "conversationId": payload.conversation_id,
        "scope": "own-devices",
        "relayIncluded": payload.cloud.as_deref().is_some_and(|c| !c.is_empty()),
    }))
}

async fn cmd_assistant_link_import(ctx: &Arc<CloudContext>, args: &Value) -> Result<Value> {
    let _relay_guard = ctx.relay_gate.lock().await;
    let code = read_str(args, "code").unwrap_or("");
    let payload = LinkCodePayload::decode(code)?;
    let local_device_id = ctx.setting_string("deviceId").await?;
    if payload.device_id == local_device_id {
        bail!("这是本机自己的连接码，请扫描另一台设备的码。");
    }
    ctx.save_secret("conversation-id", &payload.conversation_id)?;
    ctx.save_secret("conversation-key", &payload.key)?;
    ctx.save_secret("conversation-linked", "imported")?;
    {
        let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        st.conversation_id = payload.conversation_id.clone();
        st.conversation_key = payload.key.clone();
        st.linked = "imported".to_string();
        st.relay_revision = -1;
    }
    let mut relay_imported = false;
    if let Some(ref cloud_code) = payload.cloud {
        if !cloud_code.is_empty() {
            let conn = CloudConnection::decode(cloud_code)?;
            let _op = ctx.operations_gate.lock().await;
            ctx.save_secret("password", &conn.password)?;
            let mut settings = ctx.ensure_settings_loaded().await?;
            settings.insert("webDavUrl".to_string(), json!(conn.url));
            settings.insert("username".to_string(), json!(conn.username));
            ctx.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .settings = Some(settings);
            ctx.invalidate_cloud_relay();
            ctx.persist_settings().await?;
            relay_imported = true;
        }
    }
    if !payload.address.is_empty() {
        let _op = ctx.operations_gate.lock().await;
        ctx.with_peer(&payload.device_id, &payload.name, &payload.address, None)
            .await?;
    }
    ctx.confirm_own_device(&payload.device_id, &payload.name, &payload.address)
        .await?;
    ctx.reset_public_relay();
    let identity = ctx.identity().await?;
    let _ = ctx.assistant_store.configure(identity.clone()).await?;
    let notice = ctx
        .assistant_store
        .enqueue(
            &identity,
            Some(&format!("已加入文件助手：{}", ctx.device_name())),
            &[],
            None,
        )
        .await?;
    ctx.emit_assistant_changed("link.import");
    ctx.signal_assistant();
    Ok(json!({
        "joined": true,
        "conversationId": payload.conversation_id,
        "deviceId": payload.device_id,
        "name": payload.name,
        "relayImported": relay_imported,
        "linked": ctx.is_linked(),
        "membershipNotice": !notice.is_empty(),
    }))
}

// ---- Cloud attachment streaming & Quark share hooks -------------------------------------------

async fn publish_cloud_attachment(
    ctx: &CloudContext,
    identity: &AssistantIdentity,
    message: AssistantManifest,
    payload: Option<PathBuf>,
    cancel: &CancellationToken,
) -> Result<bool> {
    if message.kind == AssistantItemKind::Text {
        return Ok(false);
    }
    let accounts_state = ctx.ensure_cloud_accounts_loaded().await?;
    if accounts_state.preferences.mode == "publicRelay" {
        return Ok(false);
    }
    let is_cloud_only = accounts_state.preferences.mode == "cloudOnly";
    if message.target_device_id.is_some() {
        bail!("私聊附件不能进入共享网盘领取通道。");
    }
    let (cid, ckey) = {
        let st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.conversation_id.clone(), st.conversation_key.clone())
    };
    if identity.conversation_id != cid {
        bail!("共享会话已切换，原待发附件已保留。");
    }
    let custom = ctx.custom_relay_configured().await?;
    let Some(mut account) = ctx.default_cloud_account().await? else {
        if is_cloud_only {
            bail!("待发附件已保留。请连接可用网盘；现有自定义中转不会被新网盘替换。");
        }
        return Ok(false);
    };
    if custom {
        if is_cloud_only {
            bail!("待发附件已保留。请连接可用网盘；现有自定义中转不会被新网盘替换。");
        }
        return Ok(false);
    }

    let mut uploaded = false;
    let mut stage = "准备网盘";
    let work: Result<()> = async {
        let relay = CloudRelayClient::new(&cid, &ckey, Some(ctx.public_relay_base()?))?;
        let existing = ctx
            .cloud_payload_store
            .read()
            .await?
            .into_iter()
            .find(|m| m.offer.conversation_id == cid && m.offer.message.id == message.id);
        let mut mapping = match existing.clone() {
            Some(m) => m,
            None => {
                let ext = message
                    .name
                    .as_deref()
                    .and_then(|n| n.rfind('.').map(|i| &n[i..]))
                    .unwrap_or("");
                CloudPayloadMapping {
                    offer: CloudAttachmentOffer::create(&cid, &message)?,
                    account_id: account.id.clone(),
                    mount_path: account.mount_path.clone(),
                    object_path: format!("{}/MPT-file-{}{}", account.folder_id, message.id, ext),
                    uploaded: false,
                    share: None,
                }
            }
        };
        if mapping.account_id != account.id {
            account = accounts_state
                .accounts
                .iter()
                .find(|a| a.id == mapping.account_id && a.status == "ready")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("此待发附件所属网盘已暂停，请恢复该账号后重试。"))?;
        }
        ctx.cloud_payload_store.save(mapping.clone()).await?;
        uploaded = mapping.uploaded;
        stage = "上传文件";
        let api = open_cloud_admin(ctx, cancel).await?;
        if !mapping.uploaded {
            let mut recovered = false;
            if existing.is_some() {
                if let Ok(remote) = api
                    .open_read(&mapping.mount_path, &mapping.object_path, cancel)
                    .await
                {
                    recovered = remote.content_length() == Some(message.size as u64);
                }
            }
            if !recovered {
                let p = payload.ok_or_else(|| anyhow::anyhow!("待发附件副本不存在。"))?;
                let file = tokio::fs::File::open(p).await?;
                api.upload(
                    &mapping.mount_path,
                    &mapping.object_path,
                    file,
                    message.size,
                    cancel,
                )
                .await?;
            }
            uploaded = true;
            mapping.uploaded = true;
            ctx.cloud_payload_store.save(mapping.clone()).await?;
        }
        let still_ready = ctx
            .ensure_cloud_accounts_loaded()
            .await?
            .accounts
            .iter()
            .any(|a| a.id == mapping.account_id && a.status == "ready");
        if !still_ready {
            bail!("网盘已暂停，待发附件已保留。");
        }
        stage = "创建分享";
        if account.provider_id == "quark" && mapping.share.is_none() {
            let cookie = ctx
                .secret(&format!("cloud-account-{}", account.id))?
                .ok_or_else(|| anyhow::anyhow!("夸克登录已失效，请重新登录。"))?;
            let shares = ctx.new_quark_client()?;
            let rel_path = mapping
                .object_path
                .strip_prefix(&mapping.mount_path)
                .unwrap_or(&mapping.object_path);
            let descriptor = shares
                .create(&cookie, rel_path, mapping.offer.expires_at, cancel)
                .await?;
            mapping.share = Some(descriptor);
            ctx.cloud_payload_store.save(mapping.clone()).await?;
        }
        let locator = mapping.share.clone().map(|s| CloudShareLocator {
            version: 1,
            conversation_id: cid.clone(),
            message: mapping.offer.message.clone(),
            expires_at: mapping.offer.expires_at,
            share: s,
        });
        stage = "发布消息";
        relay.publish(&mapping.offer, locator.as_ref(), cancel).await?;
        ctx.cloud_transport_available
            .store(true, std::sync::atomic::Ordering::SeqCst);
        ctx.wake_cloud_payloads();
        ctx.emit_cloud_accounts_changed("payload");
        Ok(())
    }
    .await;

    match work {
        Ok(()) => Ok(true),
        Err(e) if cancel.is_cancelled() => Err(e),
        Err(_) if uploaded => {
            bail!("文件已上传；{stage}未完成，原消息等待重试。")
        }
        Err(e) => {
            if is_cloud_only {
                Err(e)
            } else {
                Ok(false)
            }
        }
    }
}

async fn download_cloud_share(
    ctx: &CloudContext,
    message: &AssistantManifest,
    directory: &Path,
    progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
    cancel: &CancellationToken,
) -> Result<Option<PathBuf>> {
    let (cid, ckey) = {
        let st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.conversation_id.clone(), st.conversation_key.clone())
    };
    let relay = CloudRelayClient::new(&cid, &ckey, Some(ctx.public_relay_base()?))?;
    let Some(share) = relay.read_share(message, cancel).await? else {
        return Ok(None);
    };
    let provider = ctx.new_quark_client()?;
    let resp = provider.open_read(&share.share, cancel).await?;
    if let Some(len) = resp.content_length() {
        if len != message.size as u64 {
            bail!("网盘分享文件长度与消息不符。");
        }
    }
    tokio::fs::create_dir_all(directory).await?;
    let tmp = partial_path(directory)?;
    let res: Result<PathBuf> = async {
        let mut out = tokio::fs::File::create(&tmp).await?;
        let cb_ref = progress.as_deref();
        crate::http_util::download_to_writer(
            resp,
            &mut out,
            Some(message.size),
            Duration::from_secs(60),
            cb_ref,
            cancel,
        )
        .await?;
        out.sync_all().await?;
        drop(out);
        commit_file(&tmp, directory, message.name.as_deref().unwrap_or("file"))
    }
    .await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    res.map(Some)
}

async fn build_shared_transport(
    ctx: &CloudContext,
    conversation_id: &str,
) -> Result<Option<Arc<SharedLocatorTransfer>>> {
    let custom = ctx.custom_relay_configured().await?;
    let (linked, key) = {
        let st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.linked.clone(), st.conversation_key.clone())
    };
    if custom || linked == "public" || key.len() != 64 || conversation_id.is_empty() {
        return Ok(None);
    }
    let Some(tail_base) = ctx.tail_relay_base()? else {
        return Ok(None);
    };
    let pub_base = ctx.public_relay_base()?;
    let public = SharedLocatorClient::new(
        conversation_id,
        &key,
        SharedRelayRoute::Public,
        Some(pub_base),
    )?;
    let tail = SharedLocatorClient::new(
        conversation_id,
        &key,
        SharedRelayRoute::Tail,
        Some(tail_base),
    )?;
    let transfer = SharedLocatorTransfer::new(
        public,
        tail,
        ctx.assistant_store.directory.join("shared-copy"),
    )?;
    Ok(Some(Arc::new(transfer)))
}

async fn apply_user_intents(ctx: &CloudContext) {
    let intents: Vec<(String, AssistantItemState)> = {
        let st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.user_intents.is_empty() {
            return;
        }
        st.user_intents.iter().map(|(k, v)| (k.clone(), *v)).collect()
    };
    let _ = ctx
        .assistant_store
        .mutate(|state| {
            for (id, intent) in &intents {
                if let Some(item) = state.find_mut(id) {
                    if *intent == AssistantItemState::Cancelled {
                        if item.can_cancel() {
                            item.state = *intent;
                        }
                    } else if item.state == AssistantItemState::Failed {
                        item.state = *intent;
                        item.error = None;
                    }
                }
            }
        })
        .await;
    let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    for (id, _) in intents {
        st.user_intents.remove(&id);
    }
}

// ---- Paired inbox helpers ---------------------------------------------------------------------

async fn restore_inbox_attachment(
    ctx: &Arc<CloudContext>,
    item: &AssistantItem,
    cancel: &CancellationToken,
) -> Result<()> {
    let scope = linked_item_cancel(ctx, &item.id, cancel);
    let identity = ctx.ensure_inbox_identity().await?;
    let _item_guard = ctx.inbox_item_gate.lock().await;
    if ctx
        .assistant_store
        .load()
        .await?
        .find(&item.id)
        .is_some_and(AssistantItem::has_local_content)
    {
        return Ok(());
    }
    let id = item.id.clone();
    ctx.assistant_store
        .mutate(|s| {
            if let Some(row) = s.find_mut(&id) {
                row.state = AssistantItemState::Downloading;
                row.bytes_done = 0;
                row.error = None;
            }
        })
        .await?;
    ctx.emit_assistant_changed("inbox.downloading");

    let descriptor = PublicInboxItem {
        item_id: item.id.clone(),
        kind: if item.kind == AssistantItemKind::Image {
            PublicInboxItemKind::Image
        } else {
            PublicInboxItemKind::File
        },
        name: item.name.clone(),
        size: item.size,
        created_at: Some(item.created_at),
        sender_device_id: Some(item.sender_device_id.clone()),
        sender_name: Some(item.sender_name.clone()),
        target_device_id: item.target_device_id.clone(),
    };
    let mut routes = ctx.inbox_relays()?;
    let preferred = item.source_relay.clone();
    routes.sort_by_key(|r| if Some(r.id.as_str()) == preferred.as_deref() { 0 } else { 1 });

    let mut restored = false;
    for route in routes {
        let client = PublicInboxClient::owner(
            &identity,
            Some(PublicInboxRetryPolicy::none()),
            Some(route.address.clone()),
        )?;
        let route_label = if route.id == INBOX_RELAY_TAIL {
            "tail-relay"
        } else {
            "public-relay"
        };
        ctx.assistant_store
            .mutate(|s| {
                if let Some(row) = s.find_mut(&id) {
                    row.transport_route = Some(route_label.to_string());
                }
            })
            .await?;
        if receive_inbox_item(ctx, &client, &descriptor, &route.id, true, &scope).await {
            restored = true;
            break;
        }
    }
    if !restored {
        ctx.assistant_store
            .mutate(|s| {
                if let Some(row) = s.find_mut(&id) {
                    if !row.has_local_content() && row.state != AssistantItemState::Cancelled {
                        row.state = if scope.is_cancelled() {
                            AssistantItemState::Stored
                        } else {
                            AssistantItemState::Failed
                        };
                        row.error = if scope.is_cancelled() {
                            None
                        } else {
                            Some("文件暂时无法重新下载，请确认中转服务可用且文件仍在保留期内后重试。".to_string())
                        };
                    }
                }
            })
            .await?;
        ctx.emit_assistant_changed("inbox.open");
        bail!("文件暂时无法重新下载，请确认中转服务可用且文件仍在保留期内后重试。");
    }
    ctx.emit_assistant_changed("inbox.open");
    Ok(())
}

async fn receive_inbox_item(
    ctx: &CloudContext,
    client: &PublicInboxClient,
    item: &PublicInboxItem,
    source_relay: &str,
    manual: bool,
    cancel: &CancellationToken,
) -> bool {
    let spool = ctx.root.join("inbox-spool");
    let _ = tokio::fs::create_dir_all(&spool).await;
    let rejected = spool.join(format!("{}.rejected", item.item_id));
    if rejected.exists() {
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .inbox_rejected += 1;
        let _ = client.delete_item(&item.item_id, cancel).await;
        return true;
    }
    let Ok(cached) = ctx.assistant_store.load().await else {
        return false;
    };
    let existing = cached.find(&item.item_id).cloned();
    if !manual
        && item.kind != PublicInboxItemKind::Text
        && (item.size > AUTOMATIC_DOWNLOAD_LIMIT
            || existing.as_ref().is_some_and(|e| e.manual_download_only))
        && existing.as_ref().is_none_or(|e| !e.has_local_content())
    {
        if existing.is_none() {
            let Ok(device_id) = ctx.setting_string("deviceId").await else {
                return false;
            };
            let mut pending = adopted_inbox_item(item, &device_id, None, item.size, None, source_relay);
            pending.state = AssistantItemState::Stored;
            pending.bytes_done = 0;
            let _ = ctx
                .assistant_store
                .mutate(|s| {
                    if s.find(&pending.id).is_none() {
                        s.items.push(pending);
                    }
                })
                .await;
            ctx.emit_assistant_changed("inbox.pending");
        }
        return true;
    }

    let Ok(device_id) = ctx.setting_string("deviceId").await else {
        return false;
    };
    let device_name = ctx.device_name();
    let Ok(identity) = ctx.identity().await else {
        return false;
    };
    let mut bytes = existing.as_ref().map(|e| e.bytes_done).unwrap_or(item.size);
    let scope = linked_item_cancel(ctx, &item.item_id, cancel);

    if let Some(ref ex) = existing {
        if ex.state == AssistantItemState::Available && ex.has_local_content() {
            if client
                .acknowledge(
                    &item.item_id,
                    bytes,
                    None,
                    Some(&device_id),
                    Some(&device_name),
                    &scope,
                )
                .await
                .is_ok()
            {
                note_inbox_available(ctx, None);
                return true;
            }
            return false;
        }
    }

    let work: Result<()> = async {
        if item.kind == PublicInboxItemKind::Text {
            if item.size > (MAX_TEXT_CHARACTERS as i64) * 4 {
                let reason = format!("文本超过 {MAX_TEXT_CHARACTERS} 个字符，已跳过。");
                let _ = tokio::fs::write(&rejected, &reason).await;
                ctx.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .inbox_rejected += 1;
                note_inbox_unavailable(ctx, reason, None);
                let _ = client.delete_item(&item.item_id, &scope).await;
                return Ok(());
            }
            let mut buf = Vec::new();
            let dl = client.download(&item.item_id, &mut buf, &scope).await?;
            bytes = dl.bytes;
            let text = String::from_utf8(buf)?;
            if text.chars().count() > MAX_TEXT_CHARACTERS {
                let reason = format!("文本超过 {MAX_TEXT_CHARACTERS} 个字符，已跳过。");
                let _ = tokio::fs::write(&rejected, &reason).await;
                ctx.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .inbox_rejected += 1;
                note_inbox_unavailable(ctx, reason, None);
                let _ = client.delete_item(&item.item_id, &scope).await;
                return Ok(());
            }
            let adopted =
                adopted_inbox_item(item, &device_id, None, bytes, Some(text), source_relay);
            ctx.assistant_store.adopt(&identity, adopted).await?;
        } else {
            let tmp = spool.join(format!("{}.part", item.item_id));
            let dl_res: Result<PathBuf> = async {
                let mut out = tokio::fs::File::create(&tmp).await?;
                let dl = client.download(&item.item_id, &mut out, &scope).await?;
                bytes = dl.bytes;
                out.sync_all().await?;
                drop(out);
                let dir = ctx.assistant_store.inbox_root.join(&item.item_id);
                tokio::fs::create_dir_all(&dir).await?;
                let name = validate_file_name(item.name.as_deref().unwrap_or("来件"))?;
                commit_file(&tmp, &dir, &name)
            }
            .await;
            let saved = match dl_res {
                Ok(p) => p,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(e);
                }
            };
            let adopted = adopted_inbox_item(
                item,
                &device_id,
                Some(saved.to_string_lossy().to_string()),
                bytes,
                None,
                source_relay,
            );
            let stored = ctx.assistant_store.adopt(&identity, adopted).await?;
            if let Ok(Some(exported)) = publish_downloaded_to_host(ctx, &saved).await {
                if stored.kind != AssistantItemKind::Image {
                    let _ = tokio::fs::remove_file(&saved).await;
                    let sid = stored.id.clone();
                    let _ = ctx
                        .assistant_store
                        .mutate(|s| {
                            if let Some(live) = s.find_mut(&sid) {
                                live.local_path = Some(exported);
                            }
                        })
                        .await;
                }
            }
        }
        let item_id = item.item_id.clone();
        ctx.assistant_store
            .mutate(|s| {
                if let Some(row) = s.find_mut(&item_id) {
                    if row.state != AssistantItemState::Cancelled {
                        row.state = AssistantItemState::Available;
                        row.bytes_done = bytes;
                        row.error = None;
                    }
                }
            })
            .await?;
        client
            .acknowledge(
                &item.item_id,
                bytes,
                None,
                Some(&device_id),
                Some(&device_name),
                &scope,
            )
            .await?;
        note_inbox_available(ctx, None);
        ctx.emit_assistant_changed("inbox.received");
        ctx.signal_assistant();
        Ok(())
    }
    .await;

    if let Err(err) = work {
        if !cancel.is_cancelled() {
            note_inbox_unavailable(ctx, redact_secrets(&err.to_string()), None);
        }
        return false;
    }
    true
}

fn adopted_inbox_item(
    item: &PublicInboxItem,
    local_device_id: &str,
    local_path: Option<String>,
    bytes: i64,
    text: Option<String>,
    source_relay: &str,
) -> AssistantItem {
    let kind = match item.kind {
        PublicInboxItemKind::Text => AssistantItemKind::Text,
        PublicInboxItemKind::Image => AssistantItemKind::Image,
        PublicInboxItemKind::File => AssistantItemKind::File,
    };
    let sender = item
        .sender_device_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "paired-device".to_string());
    let sender_name = item
        .sender_name
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "配对设备".to_string());
    let provenance = item
        .sender_device_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|_| PROVENANCE_PAIRED_INBOX.to_string());
    let transport_route = if kind == AssistantItemKind::Text {
        None
    } else if source_relay == INBOX_RELAY_TAIL {
        Some("tail-relay".to_string())
    } else {
        Some("public-relay".to_string())
    };
    AssistantItem {
        id: item.item_id.clone(),
        kind,
        text,
        name: item.name.clone(),
        size: bytes,
        created_at: item.created_at.unwrap_or_else(Utc::now),
        sender_device_id: sender,
        sender_name,
        target_device_id: Some(local_device_id.to_string()),
        conversation_id: None,
        provenance,
        source_relay: Some(source_relay.to_string()),
        deposit_routes: Vec::new(),
        shared_storage: None,
        shared_request_checked_at: None,
        shared_request_revision: None,
        state: AssistantItemState::Available,
        transport_route,
        bytes_done: bytes,
        local_path,
        manual_download_only: false,
        error: None,
        receipts: Vec::new(),
        attempts: 0,
        receipt_at: None,
        receipt_checked_at: None,
    }
}

fn note_inbox_available(ctx: &CloudContext, route_id: Option<&str>) {
    let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rid) = route_id {
        st.inbox_health.insert(
            rid.to_string(),
            crate::context::InboxRouteHealth {
                available: true,
                message: String::new(),
                checked_at: Some(Utc::now()),
            },
        );
    }
    st.inbox_message.clear();
    st.inbox_checked_at = Some(Utc::now());
}

fn note_inbox_unavailable(ctx: &CloudContext, message: String, route_id: Option<&str>) {
    let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rid) = route_id {
        st.inbox_health.insert(
            rid.to_string(),
            crate::context::InboxRouteHealth {
                available: false,
                message: message.clone(),
                checked_at: Some(Utc::now()),
            },
        );
    }
    st.inbox_message = message;
    st.inbox_checked_at = Some(Utc::now());
}

fn linked_item_cancel(
    ctx: &CloudContext,
    item_id: &str,
    parent: &CancellationToken,
) -> CancellationToken {
    let linked = parent.child_token();
    let item_tok = ctx.item_token(item_id);
    let linked_clone = linked.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = item_tok.cancelled() => linked_clone.cancel(),
            _ = linked_clone.cancelled() => {}
        }
    });
    linked
}

// ---- Background service entry point (`run`) ---------------------------------------------------

/// Runs a named background unit until `cancel` triggers. Zero polling while idle:
/// loops block on `Notify` or the relay's server-side long poll.
pub async fn run_unit(
    ctx: Arc<CloudContext>,
    unit: &str,
    cancel: CancellationToken,
) -> Result<()> {
    match unit {
        "relay-receive" | "transfer-cloud.relay-receive" => {
            relay_receive_loop(ctx, cancel).await;
            Ok(())
        }
        "relay-worker" | "transfer-cloud.relay-worker" => {
            relay_worker_loop(ctx, cancel).await;
            Ok(())
        }
        "inbox-receive" | "transfer-cloud.inbox-receive" => {
            inbox_receive_loop(ctx, cancel).await;
            Ok(())
        }
        "inbox-deposit" | "transfer-cloud.inbox-deposit" => {
            inbox_deposit_loop(ctx, cancel).await;
            Ok(())
        }
        "cloud-payloads" | "transfer-cloud.cloud-payloads" => {
            cloud_payload_loop(ctx, cancel).await;
            Ok(())
        }
        "all" | "transfer-cloud" | "file-transfer-cloud" => {
            let _ = ctx.ensure_settings_loaded().await?;
            let _ = ctx.ensure_history_loaded().await?;
            let _ = ctx.ensure_cloud_accounts_loaded().await?;
            let _ = ctx.ensure_conversation().await?;
            let r1 = relay_receive_loop(Arc::clone(&ctx), cancel.clone());
            let r2 = relay_worker_loop(Arc::clone(&ctx), cancel.clone());
            let r3 = inbox_receive_loop(Arc::clone(&ctx), cancel.clone());
            let r4 = inbox_deposit_loop(Arc::clone(&ctx), cancel.clone());
            let r5 = cloud_payload_loop(Arc::clone(&ctx), cancel.clone());
            tokio::join!(r1, r2, r3, r4, r5);
            ctx.openlist.lock().await.stop().await;
            ctx.set_openlist_status_cache(false, String::new());
            Ok(())
        }
        other => bail!("未知的 transfer-cloud 后台服务单元：{other}。"),
    }
}

async fn relay_receive_loop(ctx: Arc<CloudContext>, cancel: CancellationToken) {
    let mut backoff = Duration::from_secs(2);
    while !cancel.is_cancelled() {
        if !ctx.receiving_enabled.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = ctx.receive_signal.notified() => continue,
            }
        }
        if ctx.custom_relay_configured().await.unwrap_or(false) {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = ctx.receive_signal.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(OFFLINE_RECEIVE_SYNC_SECONDS)) => {}
            }
            if ctx.receiving_enabled.load(std::sync::atomic::Ordering::SeqCst) {
                ctx.relay_signal.notify_one();
            }
            continue;
        }
        let poll_tok = cancel.child_token();
        *ctx.receive_poll_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(poll_tok.clone());
        let res = async {
            let Some(relay) = ctx.ensure_registered_public_relay(&poll_tok).await? else {
                tokio::select! {
                    _ = poll_tok.cancelled() => return Ok(()),
                    _ = ctx.receive_signal.notified() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(30)) => return Ok(()),
                }
            };
            let (cid, prev_rev) = {
                let st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.conversation_id.clone(), st.relay_revision)
            };
            let since = if prev_rev < 0 { None } else { Some(prev_rev) };
            let rev = relay.changes(since, &poll_tok).await?;
            let current_cid = ctx
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .conversation_id
                .clone();
            if current_cid == cid {
                if rev != prev_rev {
                    ctx.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .relay_revision = rev;
                    ctx.advance_receipt_scan();
                    ctx.signal_assistant();
                } else if has_pending_outgoing(&ctx).await {
                    ctx.signal_assistant();
                }
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        *ctx.receive_poll_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        match res {
            Ok(()) => backoff = Duration::from_secs(2),
            Err(_) if cancel.is_cancelled() => return,
            Err(_) if poll_tok.is_cancelled() => continue,
            Err(e) if e.is::<PublicRelayAuthError>() => {
                ctx.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .relay_auth_error = e.to_string();
                ctx.emit_assistant_changed("public.authorization-required");
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = ctx.receive_signal.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                }
            }
            Err(_) => {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = ctx.receive_signal.notified() => {}
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(120));
            }
        }
    }
}

async fn has_pending_outgoing(ctx: &CloudContext) -> bool {
    let Ok(device_id) = ctx.setting_string("deviceId").await else {
        return false;
    };
    let Ok(state) = ctx.assistant_store.load().await else {
        return false;
    };
    state.items.iter().any(|i| {
        i.sender_device_id == device_id
            && matches!(i.state, AssistantItemState::Queued | AssistantItemState::Failed)
    })
}

async fn relay_worker_loop(ctx: Arc<CloudContext>, cancel: CancellationToken) {
    let mut backoff = Duration::from_secs(2);
    let mut pending_wait: Option<Duration> = None;
    while !cancel.is_cancelled() {
        match pending_wait.take() {
            None => {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = ctx.relay_signal.notified() => {}
                }
            }
            Some(wait) => {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = ctx.relay_signal.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        }
        let recovery = cancel.child_token();
        *ctx.relay_recovery_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(recovery.clone());
        let outcome = run_relay_pass(&ctx, &recovery).await;
        *ctx.relay_recovery_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        match outcome {
            Ok((result, err)) => {
                let auth_err = !ctx
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .relay_auth_error
                    .is_empty();
                if (result.retry_after.is_some() || !err.is_empty()) && !auth_err {
                    let custom = ctx.custom_relay_configured().await.unwrap_or(false);
                    pending_wait = Some(if custom {
                        result.retry_after.unwrap_or(backoff)
                    } else {
                        backoff
                    });
                    backoff = (backoff * 2).min(Duration::from_secs(120));
                } else {
                    backoff = Duration::from_secs(2);
                    pending_wait = if result.has_more {
                        Some(Duration::from_millis(250))
                    } else {
                        None
                    };
                }
            }
            Err(_) if cancel.is_cancelled() => return,
            Err(_) if recovery.is_cancelled() => {
                pending_wait = Some(Duration::ZERO);
                backoff = Duration::from_secs(2);
            }
            Err(e) => {
                ctx.note_assistant_relay_health(false, redact_secrets(&e.to_string()));
                pending_wait = Some(Duration::from_secs(5));
            }
        }
    }
}

async fn inbox_receive_loop(ctx: Arc<CloudContext>, cancel: CancellationToken) {
    while !cancel.is_cancelled() {
        if !ctx.receiving_enabled.load(std::sync::atomic::Ordering::SeqCst)
            || ctx.custom_relay_configured().await.unwrap_or(false)
        {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = ctx.inbox_signal.notified() => continue,
            }
        }
        let poll = cancel.child_token();
        *ctx.inbox_poll_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(poll.clone());
        let identity = match ctx.ensure_inbox_identity().await {
            Ok(id) => id,
            Err(e) => {
                note_inbox_unavailable(&ctx, redact_secrets(&e.to_string()), None);
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = ctx.inbox_signal.notified() => continue,
                }
            }
        };
        let routes = ctx.inbox_relays().unwrap_or_default();
        let mut set = tokio::task::JoinSet::new();
        for route in routes {
            let ctx_r = Arc::clone(&ctx);
            let id_r = identity.clone();
            let tok_r = poll.clone();
            set.spawn(async move {
                receive_inbox_route(ctx_r, route, id_r, tok_r).await;
            });
        }
        while set.join_next().await.is_some() {}
        *ctx.inbox_poll_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

async fn receive_inbox_route(
    ctx: Arc<CloudContext>,
    route: InboxRelay,
    identity: crate::models::PublicInboxIdentity,
    cancel: CancellationToken,
) {
    let mut backoff = Duration::from_secs(2);
    while ctx.receiving_enabled.load(std::sync::atomic::Ordering::SeqCst) && !cancel.is_cancelled()
    {
        let Ok(client) = PublicInboxClient::owner(
            &identity,
            Some(PublicInboxRetryPolicy::none()),
            Some(route.address.clone()),
        ) else {
            return;
        };
        match client.register(&cancel).await {
            Ok(_) => {
                note_inbox_available(&ctx, Some(&route.id));
                while ctx.receiving_enabled.load(std::sync::atomic::Ordering::SeqCst)
                    && !cancel.is_cancelled()
                {
                    let rev = ctx
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .inbox_revisions
                        .get(&route.id)
                        .copied()
                        .unwrap_or(-1);
                    let since = if rev < 0 { None } else { Some(rev) };
                    let page = match client.poll(since, None, &cancel).await {
                        Ok(p) => p,
                        Err(e) => {
                            if cancel.is_cancelled() {
                                return;
                            }
                            note_inbox_unavailable(&ctx, redact_secrets(&e.to_string()), Some(&route.id));
                            let wait = if e
                                .downcast_ref::<PublicInboxError>()
                                .is_some_and(PublicInboxError::is_auth)
                            {
                                Duration::from_secs(300)
                            } else {
                                let w = backoff;
                                backoff = (backoff * 2).min(Duration::from_secs(120));
                                w
                            };
                            tokio::select! {
                                _ = cancel.cancelled() => return,
                                _ = tokio::time::sleep(wait) => break,
                            }
                        }
                    };
                    {
                        let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.inbox_revision = page.revision;
                        st.inbox_last_items = page.items.len();
                    }
                    note_inbox_available(&ctx, Some(&route.id));
                    let mut failed = false;
                    for item in &page.items {
                        let _item_guard = ctx.inbox_item_gate.lock().await;
                        if !receive_inbox_item(&ctx, &client, item, &route.id, false, &cancel).await {
                            failed = true;
                        }
                    }
                    let next_rev = if failed || page.has_more {
                        -1
                    } else {
                        page.revision
                    };
                    ctx.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .inbox_revisions
                        .insert(route.id.clone(), next_rev);
                    if failed {
                        tokio::select! {
                            _ = cancel.cancelled() => return,
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(120));
                    } else {
                        backoff = Duration::from_secs(2);
                    }
                }
            }
            Err(_) if cancel.is_cancelled() => return,
            Err(e) => {
                note_inbox_unavailable(&ctx, redact_secrets(&e.to_string()), Some(&route.id));
                let wait = if e
                    .downcast_ref::<PublicInboxError>()
                    .is_some_and(PublicInboxError::is_auth)
                {
                    Duration::from_secs(300)
                } else {
                    let w = backoff;
                    backoff = (backoff * 2).min(Duration::from_secs(120));
                    w
                };
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        }
    }
}

async fn inbox_deposit_loop(ctx: Arc<CloudContext>, cancel: CancellationToken) {
    let mut backoff = Duration::from_secs(2);
    let mut remaining = 0usize;
    while !cancel.is_cancelled() {
        if remaining == 0 {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = ctx.deposit_signal.notified() => {}
            }
        } else {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = ctx.deposit_signal.notified() => {}
                _ = tokio::time::sleep(backoff) => {}
            }
        }
        remaining = 0;
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deposit_runs += 1;
        let step: Result<usize> = async {
            let mut count = confirm_deposit_receipts(&ctx, &cancel).await?;
            let has_conv = !ctx
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .conversation_id
                .is_empty();
            if has_conv {
                let identity = ctx.identity().await?;
                count += deposit_pending(&ctx, &identity, &cancel).await?;
            }
            Ok(count)
        }
        .await;
        match step {
            Ok(n) => remaining = n,
            Err(_) if cancel.is_cancelled() => return,
            Err(e) => {
                let msg = redact_secrets(&e.to_string());
                ctx.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .deposit_last_error = msg.clone();
                note_inbox_unavailable(&ctx, msg, None);
                remaining = 1;
            }
        }
        backoff = if remaining > 0 {
            (backoff * 2).min(Duration::from_secs(5))
        } else {
            Duration::from_secs(2)
        };
    }
}

async fn deposit_pending(
    ctx: &CloudContext,
    identity: &AssistantIdentity,
    cancel: &CancellationToken,
) -> Result<usize> {
    let custom = ctx.custom_relay_configured().await?;
    let cloud_only = ctx.cloud_only().await?;
    let fallback_delay = ctx.fallback_delay();
    let state = ctx.assistant_store.load().await?;
    let mut candidates: Vec<AssistantItem> = state
        .items
        .iter()
        .filter(|i| {
            i.sender_device_id == identity.device_id
                && i.target_device_id.is_some()
                && i.receipts.is_empty()
                && i.is_private()
                && (!cloud_only || i.kind == AssistantItemKind::Text)
                && (i.state == AssistantItemState::Queued
                    || needs_public_fallback(i, fallback_delay))
        })
        .cloned()
        .collect();
    candidates.sort_by(|a, b| a.attempts.cmp(&b.attempts).then_with(|| a.created_at.cmp(&b.created_at)));
    let mut pending = if candidates.len() > 8 { 1 } else { 0 };
    for item in candidates.into_iter().take(8) {
        if cancel.is_cancelled() {
            bail!("操作已取消。");
        }
        let target = item.target_device_id.clone().unwrap_or_default();
        if custom {
            set_deposit_state(
                ctx,
                &item.id,
                AssistantItemState::Failed,
                Some("当前使用自定义存储，私聊仅通过设备直连发送，不会转存到内置中转。"),
            )
            .await;
            continue;
        }
        let Some(inbox) = ctx.peer_inbox(&target).await? else {
            set_deposit_state(
                ctx,
                &item.id,
                AssistantItemState::Failed,
                Some("对方是旧版配对码，没有中转投递权限；请让对方重新扫码后再发送。"),
            )
            .await;
            continue;
        };
        let mut routes = ctx.inbox_relays()?;
        if needs_public_fallback(&item, fallback_delay) {
            let stored_ids: HashSet<String> = item
                .deposit_routes
                .iter()
                .filter(|r| r.stored_at.is_some())
                .map(|r| r.relay_id.clone())
                .collect();
            for prev in routes.iter().filter(|r| stored_ids.contains(&r.id)) {
                let c = PublicInboxClient::deposit(
                    &inbox,
                    Some(PublicInboxRetryPolicy::none()),
                    Some(prev.address.clone()),
                )?;
                if let Ok(Some(receipt)) = probe_deposit_receipt(&c, &item.id, cancel).await {
                    if receipt.saved {
                        confirm_inbox_receipt(ctx, &item.id, &target, &receipt).await;
                    }
                }
            }
        }
        let live = ctx.assistant_store.load().await?.find(&item.id).cloned();
        if let Some(ref l) = live {
            if !l.receipts.is_empty()
                || matches!(
                    l.state,
                    AssistantItemState::Delivered | AssistantItemState::Cancelled
                )
            {
                continue;
            }
        }
        let stick_to_public = item
            .deposit_routes
            .iter()
            .any(|r| r.relay_id == INBOX_RELAY_PUBLIC || r.stored_at.is_some());
        if stick_to_public {
            routes.retain(|r| r.id == INBOX_RELAY_PUBLIC);
        }
        let mut last_transient: Option<String> = None;
        for route in &routes {
            let scope = linked_item_cancel(ctx, &item.id, cancel);
            let client = PublicInboxClient::deposit(
                &inbox,
                Some(PublicInboxRetryPolicy::none()),
                Some(route.address.clone()),
            )?;
            match probe_deposit_receipt(&client, &item.id, &scope).await {
                Ok(Some(receipt)) => {
                    remember_deposit_route(ctx, &item.id, &route.id, true).await;
                    if receipt.saved {
                        confirm_inbox_receipt(ctx, &item.id, &target, &receipt).await;
                    } else {
                        set_deposit_state(ctx, &item.id, AssistantItemState::Stored, None).await;
                    }
                    last_transient = None;
                    break;
                }
                Ok(None) => {}
                Err(e) if is_transient_deposit_error(&e) => {
                    last_transient = Some(e.to_string());
                    continue;
                }
                Err(e) => {
                    set_deposit_state(ctx, &item.id, AssistantItemState::Failed, Some(&e.to_string()))
                        .await;
                    last_transient = None;
                    break;
                }
            }
            remember_deposit_route(ctx, &item.id, &route.id, false).await;
            let res = if item.kind == AssistantItemKind::Text {
                client
                    .deposit_text(
                        &item.id,
                        item.text.as_deref().unwrap_or(""),
                        Some(&identity.device_id),
                        Some(&identity.name),
                        Some(item.created_at),
                        Some(&target),
                        &scope,
                    )
                    .await
            } else {
                let payload = ctx.assistant_store.payload_path(&item)?;
                let Some(path) = payload else {
                    set_deposit_state(ctx, &item.id, AssistantItemState::Failed, Some("待发副本不存在。"))
                        .await;
                    break;
                };
                client
                    .deposit_file(
                        &item.id,
                        &path,
                        item.name.as_deref(),
                        Some(&identity.device_id),
                        Some(&identity.name),
                        Some(item.created_at),
                        Some(&target),
                        &scope,
                    )
                    .await
            };
            match res {
                Ok(_) => {
                    if scope.is_cancelled() {
                        break;
                    }
                    remember_deposit_route(ctx, &item.id, &route.id, true).await;
                    set_deposit_state(ctx, &item.id, AssistantItemState::Stored, None).await;
                    note_inbox_available(ctx, None);
                    last_transient = None;
                    break;
                }
                Err(e) if is_transient_deposit_error(&e) => {
                    last_transient = Some(e.to_string());
                }
                Err(e) => {
                    set_deposit_state(ctx, &item.id, AssistantItemState::Failed, Some(&e.to_string()))
                        .await;
                    last_transient = None;
                    break;
                }
            }
        }
        if let Some(err) = last_transient {
            let has_stored = item.deposit_routes.iter().any(|r| r.stored_at.is_some());
            set_deposit_state(
                ctx,
                &item.id,
                if has_stored {
                    AssistantItemState::Stored
                } else {
                    AssistantItemState::Queued
                },
                Some(&err),
            )
            .await;
            pending += 1;
        }
    }
    Ok(pending)
}

fn needs_public_fallback(item: &AssistantItem, delay: Duration) -> bool {
    if item.state != AssistantItemState::Stored {
        return false;
    }
    let has_public = item
        .deposit_routes
        .iter()
        .any(|r| r.relay_id == INBOX_RELAY_PUBLIC && r.stored_at.is_some());
    if has_public {
        return false;
    }
    let now = Utc::now();
    item.deposit_routes.iter().any(|r| {
        r.relay_id == INBOX_RELAY_TAIL
            && r.stored_at.is_some_and(|at| {
                now.signed_duration_since(at).to_std().unwrap_or(Duration::ZERO) >= delay
            })
    })
}

async fn probe_deposit_receipt(
    client: &PublicInboxClient,
    item_id: &str,
    cancel: &CancellationToken,
) -> Result<Option<PublicInboxReceipt>> {
    let budget = cancel.child_token();
    let res = tokio::time::timeout(Duration::from_secs(4), client.get_receipt(item_id, &budget)).await;
    match res {
        Ok(Ok(receipt)) => Ok(Some(receipt)),
        Ok(Err(e)) => {
            if e.downcast_ref::<PublicInboxError>()
                .is_some_and(PublicInboxError::is_not_found)
            {
                Ok(None)
            } else {
                Err(e)
            }
        }
        Err(_) => Err(anyhow::Error::new(PublicInboxError {
            kind: PublicInboxErrorKind::Unavailable,
            message: "中转服务暂时无法连接。".to_string(),
            code: None,
            detail: None,
            status: None,
            retry_after: None,
            attempts: 1,
        })),
    }
}

fn is_transient_deposit_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<PublicInboxError>()
        .is_some_and(PublicInboxError::is_transient)
}

async fn remember_deposit_route(
    ctx: &CloudContext,
    item_id: &str,
    relay_id: &str,
    stored: bool,
) {
    let id = item_id.to_string();
    let rid = relay_id.to_string();
    let _ = ctx
        .assistant_store
        .mutate(|s| {
            if let Some(item) = s.find_mut(&id) {
                if matches!(
                    item.state,
                    AssistantItemState::Cancelled | AssistantItemState::Delivered
                ) {
                    return;
                }
                let now = Utc::now();
                let old = item
                    .deposit_routes
                    .iter()
                    .find(|r| r.relay_id == rid)
                    .cloned();
                let entry = crate::models::AssistantDepositRoute {
                    relay_id: rid.clone(),
                    attempted_at: old.as_ref().map(|r| r.attempted_at).unwrap_or(now),
                    stored_at: if stored {
                        old.and_then(|r| r.stored_at).or(Some(now))
                    } else {
                        old.and_then(|r| r.stored_at)
                    },
                };
                item.deposit_routes.retain(|r| r.relay_id != rid);
                item.deposit_routes.push(entry);
                if !stored {
                    item.attempts += 1;
                }
            }
        })
        .await;
}

async fn set_deposit_state(
    ctx: &CloudContext,
    item_id: &str,
    state: AssistantItemState,
    message: Option<&str>,
) {
    let id = item_id.to_string();
    let error = message.map(redact_secrets);
    let mut changed = false;
    let _ = ctx
        .assistant_store
        .mutate_if_changed(|s| {
            let Some(row) = s.find_mut(&id) else {
                return Ok(false);
            };
            if matches!(
                row.state,
                AssistantItemState::Delivered | AssistantItemState::Cancelled
            ) {
                return Ok(false);
            }
            let bytes_done = if state == AssistantItemState::Stored {
                row.size
            } else {
                row.bytes_done
            };
            if row.state == state && row.error == error && row.bytes_done == bytes_done {
                return Ok(false);
            }
            row.state = state;
            row.error = error;
            row.bytes_done = bytes_done;
            changed = true;
            Ok(true)
        })
        .await;
    if changed {
        ctx.emit_assistant_changed("inbox.deposit");
    }
}

async fn confirm_deposit_receipts(ctx: &CloudContext, cancel: &CancellationToken) -> Result<usize> {
    if ctx.custom_relay_configured().await? {
        return Ok(0);
    }
    let device_id = ctx.setting_string("deviceId").await?;
    let state = ctx.assistant_store.load().await?;
    let mut candidates = Vec::new();
    for item in &state.items {
        if item.sender_device_id != device_id
            || !item.is_private()
            || !matches!(item.state, AssistantItemState::Stored | AssistantItemState::Queued)
            || !item.receipts.is_empty()
            || (item.deposit_routes.is_empty() && item.state != AssistantItemState::Stored)
        {
            continue;
        }
        let Some(ref target) = item.target_device_id else {
            continue;
        };
        if ctx.find_peer_field(target, "inboxId").await.is_empty() {
            continue;
        }
        candidates.push(item.clone());
    }
    candidates.sort_by(|a, b| {
        a.receipt_checked_at
            .cmp(&b.receipt_checked_at)
            .then_with(|| a.created_at.cmp(&b.created_at))
    });
    let outstanding_extra = candidates.len().saturating_sub(8);
    let mut outstanding = outstanding_extra;
    let all_routes = ctx.inbox_relays()?;
    for item in candidates.into_iter().take(8) {
        if cancel.is_cancelled() {
            bail!("操作已取消。");
        }
        let target = item.target_device_id.clone().unwrap_or_default();
        let Some(inbox) = ctx.peer_inbox(&target).await? else {
            continue;
        };
        let route_ids: Vec<String> = if item.deposit_routes.is_empty() {
            vec![INBOX_RELAY_PUBLIC.to_string()]
        } else {
            item.deposit_routes.iter().map(|r| r.relay_id.clone()).collect()
        };
        let mut delivered = false;
        for route in all_routes.iter().filter(|r| route_ids.contains(&r.id)) {
            let client = PublicInboxClient::deposit(
                &inbox,
                Some(PublicInboxRetryPolicy::none()),
                Some(route.address.clone()),
            )?;
            let id = item.id.clone();
            let _ = ctx
                .assistant_store
                .mutate(|s| {
                    if let Some(row) = s.find_mut(&id) {
                        row.receipt_checked_at = Some(Utc::now());
                    }
                })
                .await;
            let scope = linked_item_cancel(ctx, &item.id, cancel);
            match probe_deposit_receipt(&client, &item.id, &scope).await {
                Ok(receipt_opt) => {
                    ctx.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .deposit_confirm_reads += 1;
                    if let Some(receipt) = receipt_opt {
                        if receipt.saved {
                            confirm_inbox_receipt(ctx, &item.id, &target, &receipt).await;
                            delivered = true;
                            break;
                        }
                    }
                }
                Err(e) if e.downcast_ref::<PublicInboxError>().is_some_and(PublicInboxError::is_auth) => {
                    set_deposit_state(ctx, &item.id, AssistantItemState::Failed, Some(&e.to_string()))
                        .await;
                    delivered = true;
                    break;
                }
                Err(e) => {
                    note_inbox_unavailable(ctx, redact_secrets(&e.to_string()), None);
                }
            }
        }
        if !delivered {
            outstanding += 1;
        }
    }
    Ok(outstanding)
}

async fn confirm_inbox_receipt(
    ctx: &CloudContext,
    item_id: &str,
    device_id: &str,
    receipt: &PublicInboxReceipt,
) {
    let id = item_id.to_string();
    let did = device_id.to_string();
    let dname = receipt
        .device_name
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| did.clone());
    let saved_at = receipt.saved_at.unwrap_or_else(Utc::now);
    let bytes = receipt.bytes.unwrap_or(0);
    let mut confirmed = false;
    let _ = ctx
        .assistant_store
        .mutate_if_changed(|s| {
            let Some(row) = s.find_mut(&id) else {
                return Ok(false);
            };
            if matches!(
                row.state,
                AssistantItemState::Cancelled | AssistantItemState::Delivered
            ) {
                return Ok(false);
            }
            row.receipts.retain(|r| r.device_id != did);
            row.receipts.push(AssistantReceipt {
                item_id: row.id.clone(),
                device_id: did.clone(),
                device_name: dname,
                saved_at,
                bytes,
            });
            row.state = AssistantItemState::Delivered;
            row.error = None;
            s.remember(&id);
            confirmed = true;
            Ok(true)
        })
        .await;
    if confirmed {
        ctx.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deposit_confirm_marked += 1;
        note_inbox_available(ctx, None);
        ctx.emit_assistant_changed("inbox.delivered");
    }
}

async fn cloud_payload_loop(ctx: Arc<CloudContext>, cancel: CancellationToken) {
    let mut retries: HashMap<String, (tokio::time::Instant, chrono::DateTime<Utc>)> = HashMap::new();
    while !cancel.is_cancelled() {
        let step: Result<()> = async {
            let (cid, ckey) = {
                let st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.conversation_id.clone(), st.conversation_key.clone())
            };
            let accounts = ctx.ensure_cloud_accounts_loaded().await?;
            let mappings = ctx.cloud_payload_store.read().await?;
            let now = Utc::now();
            let active: Vec<CloudPayloadMapping> = mappings
                .into_iter()
                .filter(|m| {
                    m.uploaded
                        && m.offer.conversation_id == cid
                        && m.offer.expires_at > now
                        && accounts
                            .accounts
                            .iter()
                            .any(|a| a.id == m.account_id && a.status == "ready")
                })
                .collect();
            if active.is_empty() || cid.is_empty() || ckey.len() != 64 {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    _ = ctx.cloud_payload_signal.notified() => return Ok(()),
                }
            }
            let relay = CloudRelayClient::new(&cid, &ckey, Some(ctx.public_relay_base()?))?;
            retries.retain(|_, (_, exp)| *exp > now);
            let device_id = ctx.setting_string("deviceId").await?;
            let requests = relay.requests(&device_id, &cancel).await?;
            let mut wait_again = false;
            for req in requests {
                let mapping = active
                    .iter()
                    .find(|m| m.offer.matches(&req, &cid, Utc::now()));
                let Some(m) = mapping else {
                    wait_again = true;
                    continue;
                };
                if let Some((next_at, _)) = retries.get(&req.request_id) {
                    if *next_at > tokio::time::Instant::now() {
                        wait_again = true;
                        continue;
                    }
                }
                let item_cancelled = ctx
                    .assistant_store
                    .load()
                    .await?
                    .find(&m.offer.message.id)
                    .is_some_and(|i| i.state == AssistantItemState::Cancelled);
                if item_cancelled {
                    wait_again = true;
                    continue;
                }
                let fulfil_res: Result<()> = async {
                    let api = open_cloud_admin(&ctx, &cancel).await?;
                    let resp = api
                        .open_read(&m.mount_path, &m.object_path, &cancel)
                        .await?;
                    if let Some(size) = resp.content_length() {
                        if size != m.offer.message.size as u64 {
                            bail!("网盘文件长度与助手条目记录不符。");
                        }
                    }
                    let mut stream = resp;
                    let (mut tx, rx) = tokio::io::duplex(64 * 1024);
                    let pump = tokio::spawn(async move {
                        while let Some(chunk) = match stream.chunk().await {
                            Ok(c) => c,
                            Err(_) => return Err(anyhow::anyhow!("读取网盘流失败。")),
                        } {
                            if tx.write_all(&chunk).await.is_err() {
                                return Err(anyhow::anyhow!("写入中转流失败。"));
                            }
                        }
                        tx.shutdown().await?;
                        Ok::<(), anyhow::Error>(())
                    });
                    let fulfil_out = relay.fulfil(&req, rx, &cancel).await;
                    if fulfil_out.is_err() {
                        pump.abort();
                    } else {
                        match pump.await {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => return Err(e),
                            Err(_) => bail!("网盘流转发任务异常终止。"),
                        }
                    }
                    fulfil_out
                }
                .await;
                match fulfil_res {
                    Ok(()) => {
                        retries.remove(&req.request_id);
                    }
                    Err(_) if cancel.is_cancelled() => return Ok(()),
                    Err(_) => {
                        retries.insert(
                            req.request_id,
                            (
                                tokio::time::Instant::now() + Duration::from_secs(2),
                                req.expires_at,
                            ),
                        );
                        wait_again = true;
                    }
                }
            }
            if wait_again {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    _ = ctx.cloud_payload_signal.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
            Ok(())
        }
        .await;
        if step.is_err() && !cancel.is_cancelled() {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = ctx.cloud_payload_signal.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
        }
    }
}

fn read_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn required_item_id(args: &Value) -> Result<String> {
    let value = read_str(args, "itemId").unwrap_or("").trim();
    if value.is_empty() {
        bail!("请选择要操作的条目。");
    }
    if !is_any_hex_32(value) {
        bail!("条目编号无效。");
    }
    Ok(value.to_string())
}
