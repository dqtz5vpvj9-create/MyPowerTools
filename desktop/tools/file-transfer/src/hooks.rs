use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::assistant::AssistantIdentity;
use crate::codes::CloudConnection;
use crate::secrets::SecretStore;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudFile {
    pub version: i32,
    pub id: String,
    pub name: String,
    pub size: i64,
    #[serde(default)]
    pub sender: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelaySyncSummary {
    pub published: i64,
    pub failed: i64,
    pub received: i64,
    pub downloaded: i64,
    pub receipts_written: i64,
    pub receipts_read: i64,
    pub has_more: bool,
    pub message: String,
    #[serde(default)]
    pub reachable: bool,
    #[serde(default)]
    pub verified_members: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicRoomGrant {
    pub conversation_id: String,
    pub token: String,
}

/// Safe hook for cloud/OpenList operations delegated to sibling crates.
pub trait CloudHook: Send + Sync + 'static {
    fn check_connection<'a>(
        &'a self,
        conn: CloudConnection,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<()>>;

    fn list<'a>(
        &'a self,
        conn: CloudConnection,
        recipient: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Vec<CloudFile>>>;

    fn upload<'a>(
        &'a self,
        conn: CloudConnection,
        path: PathBuf,
        recipient: String,
        sender: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<CloudFile>>;

    fn download<'a>(
        &'a self,
        conn: CloudConnection,
        recipient: String,
        file: CloudFile,
        directory: PathBuf,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<PathBuf>>;

    fn openlist_start<'a>(
        &'a self,
        listen_address: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Value>>;

    fn openlist_stop<'a>(&'a self, cancel: CancellationToken) -> BoxFuture<'a, anyhow::Result<()>>;

    fn openlist_connect<'a>(
        &'a self,
        url: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Value>>;

    fn openlist_status(&self) -> (bool, String) {
        (false, String::new())
    }

    fn cloud_account_command<'a>(
        &'a self,
        subcommand: String,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Value>>;

    fn upload_with_progress<'a>(
        &'a self,
        conn: CloudConnection,
        path: PathBuf,
        recipient: String,
        sender: String,
        _on_progress: Arc<dyn Fn(i64, i64) + Send + Sync>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<CloudFile>> {
        self.upload(conn, path, recipient, sender, cancel)
    }

    fn download_with_progress<'a>(
        &'a self,
        conn: CloudConnection,
        recipient: String,
        file: CloudFile,
        directory: PathBuf,
        _on_progress: Arc<dyn Fn(i64, i64) + Send + Sync>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<PathBuf>> {
        self.download(conn, recipient, file, directory, cancel)
    }

    /// When true, all `file-transfer.cloud.accounts.*` subcommands delegate to
    /// [`Self::cloud_account_command`] so authorization state lives in one place.
    fn delegates_all_cloud_accounts(&self) -> bool {
        false
    }
}

/// Safe hook for public relay, deposit inbox, and public room delegated to sibling crates.
pub trait RelayHook: Send + Sync + 'static {
    fn sync_assistant<'a>(
        &'a self,
        identity: AssistantIdentity,
        conversation_key: String,
        custom_cloud: Option<CloudConnection>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<RelaySyncSummary>>;

    fn ensure_local<'a>(
        &'a self,
        identity: AssistantIdentity,
        conversation_key: String,
        custom_cloud: Option<CloudConnection>,
        item_id: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<()>>;

    fn authorize_public_room<'a>(
        &'a self,
        device_id: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<PublicRoomGrant>>;

    fn relay_state(&self) -> Option<(String, String)> {
        None
    }

    fn relay_summary(&self, _custom: bool, _receiving: bool) -> Option<Value> {
        None
    }

    fn inbox_state(&self) -> Option<Value> {
        None
    }

    fn cancel_item(&self, _item_id: &str) {}
}

/// Optional downloads publisher hook (matching legacy `IDownloadsService`).
pub trait DownloadsHook: Send + Sync + 'static {
    fn publish<'a>(
        &'a self,
        path: &'a Path,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>>;
}

/// Optional network override hook for deterministic tests.
pub trait NetworkHook: Send + Sync + 'static {
    fn local_addresses(&self) -> Vec<String>;
    fn listen_port(&self) -> u16 {
        crate::files::PORT
    }
    fn peer_port(&self, _device_id: &str, _address: &str) -> u16 {
        crate::files::PORT
    }
    fn disable_system_discovery(&self) -> bool {
        false
    }
}

/// Collection of optional sibling hooks registered per `MPT_DATA_ROOT`.
#[derive(Clone, Default)]
pub struct ExternalHooks {
    /// Display name shared by pairing, local transfer and cloud identity.
    pub device_name: Option<String>,
    pub cloud: Option<Arc<dyn CloudHook>>,
    pub relay: Option<Arc<dyn RelayHook>>,
    pub downloads: Option<Arc<dyn DownloadsHook>>,
    pub secrets: Option<Arc<dyn SecretStore>>,
    pub network: Option<Arc<dyn NetworkHook>>,
    pub assistant_state_gate: Option<Arc<tokio::sync::Mutex<()>>>,
    pub assistant_sync_gate: Option<Arc<tokio::sync::Mutex<()>>>,
    pub inbox_gate: Option<Arc<tokio::sync::Mutex<()>>>,
    pub publishing_gate: Option<Arc<tokio::sync::Mutex<()>>>,
    /// When true, runtime initialization fails instead of falling back to plaintext `FileSecretStore`.
    pub require_external_secrets: bool,
    /// Optional notification fired after settings, conversation, inbox, receiving, assistant, or cloud state mutates.
    pub on_state_changed: Option<Arc<dyn Fn(&str) + Send + Sync + 'static>>,
}
