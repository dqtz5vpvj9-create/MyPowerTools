//! `mpt-transfer`: unified Rust integration crate combining `mpt-file-transfer` (direct TCP,
//! discovery, pairing, first-contact authorization, WebDrop) and `mpt-transfer-cloud` (WebDAV
//! relay, managed OpenList, cloud provider accounts, public relay shared queues, paired deposit
//! inbox, and public room authorization).

pub mod hooks;
pub mod paths;
pub mod runtime;
pub mod secrets;

use std::path::{Path, PathBuf};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use mpt_file_transfer::{COMMANDS, DownloadsHook, MODULE_ID, NetworkHook, RuntimeEvent};
pub use mpt_transfer_cloud::public_inbox::InboxRelay;
pub use mpt_transfer_cloud::{MemorySecretStore, OsSecretStore, SecretStore};
pub use paths::{
    MPT_DATA_ROOT_ENV, canonical_root_key, expand_env_path, expand_env_path_with, resolve_data_dir,
    resolve_data_root_from_env, resolve_default_runtime_root, resolve_legacy_module_dir,
};
pub use runtime::{
    TransferEvent, TransferOverrides, register_overrides, shutdown_all, subscribe_events,
};
pub use secrets::{CloudSecretAdapter, default_secret_store, memory_secret_store};

pub const SERVICE_UNIT: &str = "file-transfer.service";

/// Returns all 52 exact legacy command identifiers exposed by `file-transfer`.
pub fn list_commands() -> &'static [&'static str] {
    COMMANDS
}

/// Executes any `file-transfer.*` command against `root` (`MPT_DATA_ROOT` or direct tool data dir).
pub async fn execute(root: &Path, command: &str, args: Value) -> anyhow::Result<Value> {
    runtime::execute(root, command, args).await
}

/// Runs the long-lived `file-transfer` service unit (primarily `"file-transfer.service"`).
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> anyhow::Result<()> {
    runtime::run(root, unit, cancel).await
}

/// Gracefully shuts down all active listeners, background loops, OpenList, WebDrop, and state for `root`.
pub async fn shutdown(root: &Path) -> anyhow::Result<()> {
    runtime::shutdown(root).await
}
