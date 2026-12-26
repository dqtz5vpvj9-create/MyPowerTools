pub mod assistant;
pub mod authorization;
pub mod batch;
pub mod codes;
pub mod discovery;
pub mod encoding;
pub mod files;
pub mod hooks;
pub mod redact;
pub mod runtime;
pub mod secrets;
pub mod storage;
pub mod url_policy;
pub mod webdrop;
pub mod wire;

use std::path::{Path, PathBuf};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use hooks::{
    BoxFuture, CloudFile, CloudHook, DownloadsHook, ExternalHooks, NetworkHook, PublicRoomGrant,
    RelayHook, RelaySyncSummary,
};
pub use redact::redact_log;
pub use runtime::{
    COMMANDS, MODULE_ID, RuntimeEvent, TransferRuntime, get_or_init_runtime, register_hooks,
    shutdown_runtime, subscribe_events,
};
pub use secrets::{FileSecretStore, SecretStore};

/// Returns all exact command identifiers supported by the `file-transfer` module.
pub fn list_commands() -> &'static [&'static str] {
    COMMANDS
}

/// Executes any `file-transfer.*` command against the given `MPT_DATA_ROOT`.
///
/// Shared state is kept per canonicalized `root`. Read/inspect/code commands perform zero network
/// I/O and never rely on a live installation. Cloud/OpenList and public-relay operations delegate
/// safely to hooks registered via [`register_hooks`] and report unavailable errors when absent.
pub async fn execute(root: &Path, command: &str, args: Value) -> anyhow::Result<Value> {
    let runtime = get_or_init_runtime(root).await?;
    match runtime.execute(command, args).await {
        Ok(value) => Ok(value),
        Err(err) => Err(anyhow::anyhow!("{}", redact_log(&err.to_string()))),
    }
}

/// Runs a long-lived background service unit for `file-transfer` on Tokio 1.
///
/// Supported units:
/// - `""`, `"file-transfer"`, `"file-transfer.service"`, `"file-transfer.receive"`,
///   `"file-transfer.assistant"`: passive direct TCP receiver, optional LAN beacon, and
///   event-driven assistant direct-delivery worker.
/// - `"file-transfer.webdrop"`: manages active WebDrop lifetime until cancelled.
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> anyhow::Result<()> {
    let runtime = get_or_init_runtime(&root).await?;
    runtime.run_service(&unit, cancel).await
}

/// Shuts down and removes the cached runtime state for `root` (useful for graceful exit and tests).
pub async fn shutdown(root: &Path) -> anyhow::Result<()> {
    shutdown_runtime(root).await
}
