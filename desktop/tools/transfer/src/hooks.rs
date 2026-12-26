//! Real sibling hook implementations connecting `mpt-file-transfer` to `mpt-transfer-cloud`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use mpt_file_transfer::assistant::AssistantIdentity;
use mpt_file_transfer::codes::CloudConnection;
use mpt_file_transfer::hooks::{
    BoxFuture, CloudFile, CloudHook, DownloadsHook, PublicRoomGrant, RelayHook, RelaySyncSummary,
};
use mpt_transfer_cloud::commands::{
    ensure_local_assistant_item, execute_cloud_account_subcommand, openlist_connect_account,
    openlist_start_managed, openlist_stop_managed, sync_assistant_pass,
};
use mpt_transfer_cloud::context::{CloudContext, DownloadPublisher};
use mpt_transfer_cloud::models::CloudFile as CloudCrateFile;
use mpt_transfer_cloud::public_relay::request_public_room_authorization;
use mpt_transfer_cloud::redact::redact_secrets;
use mpt_transfer_cloud::webdav::OpenListClient;

const CHECK_TIMEOUT: Duration = Duration::from_secs(8);

/// Adapts `mpt_file_transfer::DownloadsHook` into `mpt_transfer_cloud::DownloadPublisher`.
pub struct DownloadsAdapter {
    inner: Arc<dyn DownloadsHook>,
    cancel: CancellationToken,
}

impl DownloadsAdapter {
    pub fn new(inner: Arc<dyn DownloadsHook>, cancel: CancellationToken) -> Self {
        Self { inner, cancel }
    }
}

impl DownloadPublisher for DownloadsAdapter {
    fn publish_and_locate(
        &self,
        path: &Path,
    ) -> mpt_transfer_cloud::assistant_sync::BoxFuture<'_, anyhow::Result<Option<String>>> {
        let inner = Arc::clone(&self.inner);
        let cancel = self.cancel.clone();
        let path_owned = path.to_path_buf();
        Box::pin(async move { inner.publish(&path_owned, cancel).await })
    }
}

/// Real `CloudHook` delegating WebDAV relay, managed OpenList, and cloud account management to
/// `mpt-transfer-cloud`.
pub struct IntegratedCloudHook {
    ctx: Arc<CloudContext>,
}

impl IntegratedCloudHook {
    pub fn new(ctx: Arc<CloudContext>) -> Self {
        Self { ctx }
    }

    fn build_client(conn: &CloudConnection) -> anyhow::Result<OpenListClient> {
        OpenListClient::new(&conn.url, &conn.username, &conn.password)
    }

    fn to_cloud_file(file: &CloudFile) -> anyhow::Result<CloudCrateFile> {
        let created_at = DateTime::parse_from_rfc3339(&file.created_at)
            .map(|dt| dt.with_timezone(&Utc))
            .with_context(|| "网盘收件记录时间格式无效。")?;
        let converted = CloudCrateFile {
            version: file.version,
            id: file.id.clone(),
            name: file.name.clone(),
            size: file.size,
            sender: file.sender.clone(),
            created_at,
        };
        converted.validate()?;
        Ok(converted)
    }

    fn from_cloud_file(file: CloudCrateFile) -> CloudFile {
        CloudFile {
            version: file.version,
            id: file.id,
            name: file.name,
            size: file.size,
            sender: file.sender,
            created_at: file.created_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        }
    }
}

impl CloudHook for IntegratedCloudHook {
    fn check_connection<'a>(
        &'a self,
        conn: CloudConnection,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let client = Self::build_client(&conn)?;
            match tokio::time::timeout(CHECK_TIMEOUT, client.check(&cancel)).await {
                Ok(Ok(())) => {
                    self.ctx.note_cloud_reachable();
                    Ok(())
                }
                Ok(Err(err)) => {
                    let msg = redact_secrets(&err.to_string());
                    self.ctx.note_cloud_unreachable(msg.clone());
                    bail!("{msg}");
                }
                Err(_) => {
                    let msg = "连接中转网盘超时，请检查地址、网络和网盘状态。".to_string();
                    self.ctx.note_cloud_unreachable(msg.clone());
                    bail!("{msg}");
                }
            }
        })
    }

    fn list<'a>(
        &'a self,
        conn: CloudConnection,
        recipient: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Vec<CloudFile>>> {
        Box::pin(async move {
            let client = Self::build_client(&conn)?;
            match client.list(&recipient, &cancel).await {
                Ok(items) => {
                    self.ctx.note_cloud_reachable();
                    Ok(items.into_iter().map(Self::from_cloud_file).collect())
                }
                Err(err) => {
                    let msg = redact_secrets(&err.to_string());
                    self.ctx.note_cloud_unreachable(msg.clone());
                    bail!("{msg}");
                }
            }
        })
    }

    fn upload<'a>(
        &'a self,
        conn: CloudConnection,
        path: PathBuf,
        recipient: String,
        sender: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<CloudFile>> {
        let noop: Arc<dyn Fn(i64, i64) + Send + Sync> = Arc::new(|_, _| {});
        self.upload_with_progress(conn, path, recipient, sender, noop, cancel)
    }

    fn upload_with_progress<'a>(
        &'a self,
        conn: CloudConnection,
        path: PathBuf,
        recipient: String,
        sender: String,
        on_progress: Arc<dyn Fn(i64, i64) + Send + Sync>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<CloudFile>> {
        Box::pin(async move {
            let client = Self::build_client(&conn)?;
            match client
                .upload(&path, &recipient, &sender, Some(on_progress), &cancel)
                .await
            {
                Ok(item) => {
                    self.ctx.note_cloud_reachable();
                    Ok(Self::from_cloud_file(item))
                }
                Err(err) => Err(anyhow::anyhow!("{}", redact_secrets(&err.to_string()))),
            }
        })
    }

    fn download<'a>(
        &'a self,
        conn: CloudConnection,
        recipient: String,
        file: CloudFile,
        directory: PathBuf,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<PathBuf>> {
        let noop: Arc<dyn Fn(i64, i64) + Send + Sync> = Arc::new(|_, _| {});
        self.download_with_progress(conn, recipient, file, directory, noop, cancel)
    }

    fn download_with_progress<'a>(
        &'a self,
        conn: CloudConnection,
        recipient: String,
        file: CloudFile,
        directory: PathBuf,
        on_progress: Arc<dyn Fn(i64, i64) + Send + Sync>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<PathBuf>> {
        Box::pin(async move {
            let client = Self::build_client(&conn)?;
            let cf = Self::to_cloud_file(&file)?;
            let cb_ref = on_progress.as_ref();
            match client
                .download(&recipient, &cf, &directory, Some(cb_ref), &cancel)
                .await
            {
                Ok(saved) => {
                    self.ctx.note_cloud_reachable();
                    Ok(saved)
                }
                Err(err) => Err(anyhow::anyhow!("{}", redact_secrets(&err.to_string()))),
            }
        })
    }

    fn openlist_start<'a>(
        &'a self,
        listen_address: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            openlist_start_managed(&self.ctx, &listen_address, &cancel)
                .await
                .map_err(|err| anyhow::anyhow!("{}", redact_secrets(&err.to_string())))
        })
    }

    fn openlist_stop<'a>(&'a self, _cancel: CancellationToken) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let _ = openlist_stop_managed(&self.ctx).await?;
            Ok(())
        })
    }

    fn openlist_connect<'a>(
        &'a self,
        url: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            openlist_connect_account(&self.ctx, &url, &cancel)
                .await
                .map_err(|err| anyhow::anyhow!("{}", redact_secrets(&err.to_string())))
        })
    }

    fn openlist_status(&self) -> (bool, String) {
        self.ctx.openlist_status_snapshot()
    }

    fn cloud_account_command<'a>(
        &'a self,
        subcommand: String,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            execute_cloud_account_subcommand(&self.ctx, &subcommand, &args, &cancel)
                .await
                .map_err(|err| anyhow::anyhow!("{}", redact_secrets(&err.to_string())))
        })
    }

    fn delegates_all_cloud_accounts(&self) -> bool {
        true
    }
}

/// Real `RelayHook` delegating public relay sync, shared locator transfer, cloud shares, paired
/// inbox restoration, and public-room enrollment to `mpt-transfer-cloud`.
pub struct IntegratedRelayHook {
    ctx: Arc<CloudContext>,
}

impl IntegratedRelayHook {
    pub fn new(ctx: Arc<CloudContext>) -> Self {
        Self { ctx }
    }

    fn custom_configured_sync(&self) -> bool {
        let linked_is_public = self
            .ctx
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .linked
            .starts_with("public");
        if linked_is_public {
            return false;
        }
        let provider = self
            .ctx
            .overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .settings_provider
            .clone();
        if let Some(get_live) = provider {
            let s = get_live();
            let url = s.get("webDavUrl").and_then(Value::as_str).unwrap_or("");
            let user = s.get("username").and_then(Value::as_str).unwrap_or("");
            return !url.is_empty() && !user.is_empty();
        }
        false
    }
}

impl RelayHook for IntegratedRelayHook {
    fn sync_assistant<'a>(
        &'a self,
        _identity: AssistantIdentity,
        _conversation_key: String,
        _custom_cloud: Option<CloudConnection>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<RelaySyncSummary>> {
        Box::pin(async move {
            let _ = self.ctx.refresh_conversation_from_secrets();
            let (result, err_msg) = sync_assistant_pass(&self.ctx, &cancel)
                .await
                .map_err(|err| anyhow::anyhow!("{}", redact_secrets(&err.to_string())))?;
            let reachable = result.retry_after.is_none() && err_msg.is_empty();
            let message = if !err_msg.is_empty() {
                err_msg
            } else {
                result.message
            };
            let verified_members = result
                .verified
                .into_iter()
                .map(|m| (m.device_id, m.name))
                .collect();
            Ok(RelaySyncSummary {
                published: result.published as i64,
                failed: result.failed as i64,
                received: result.received as i64,
                downloaded: result.downloaded as i64,
                receipts_written: result.receipts_written as i64,
                receipts_read: result.receipts_read as i64,
                has_more: result.has_more,
                message,
                reachable,
                verified_members,
            })
        })
    }

    fn ensure_local<'a>(
        &'a self,
        _identity: AssistantIdentity,
        _conversation_key: String,
        _custom_cloud: Option<CloudConnection>,
        item_id: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let _ = self.ctx.refresh_conversation_from_secrets();
            let _ = ensure_local_assistant_item(&self.ctx, &item_id, &cancel)
                .await
                .map_err(|err| anyhow::anyhow!("{}", redact_secrets(&err.to_string())))?;
            Ok(())
        })
    }

    fn authorize_public_room<'a>(
        &'a self,
        device_id: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<PublicRoomGrant>> {
        Box::pin(async move {
            let base = self.ctx.public_relay_base()?;
            let (conversation_id, token) =
                request_public_room_authorization(&base, &device_id, &cancel)
                    .await
                    .map_err(|err| anyhow::anyhow!("{}", redact_secrets(&err.to_string())))?;
            Ok(PublicRoomGrant {
                conversation_id,
                token,
            })
        })
    }

    fn relay_state(&self) -> Option<(String, String)> {
        let custom = self.custom_configured_sync();
        let val = self.ctx.relay_state_json_sync(custom, false);
        let state = val.get("state").and_then(Value::as_str)?.to_string();
        let message = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Some((state, message))
    }

    fn relay_summary(&self, custom: bool, receiving: bool) -> Option<Value> {
        Some(self.ctx.relay_state_json_sync(custom, receiving))
    }

    fn inbox_state(&self) -> Option<Value> {
        let custom = self.custom_configured_sync();
        Some(self.ctx.inbox_state_json_sync(custom))
    }

    fn cancel_item(&self, item_id: &str) {
        self.ctx.cancel_item_token(item_id);
    }
}
