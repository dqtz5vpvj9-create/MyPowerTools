//! `mpt-transfer-cloud`: Rust backend for MyPowerTools file-transfer cloud storage,
//! OpenList runtime lifecycle, WebDAV relay protocol, public relay shared chat queues,
//! device-pairing deposit inbox, and assistant public room interoperability.
//!
//! ## Required Entry Points
//! - [`execute`]: Dispatches `file-transfer.cloud.*`, `file-transfer.openlist.*`,
//!   `file-transfer.send.cloud`, `file-transfer.assistant.public.*`, `file-transfer.cancel`,
//!   and assistant cloud/relay commands against a specific `root = MPT_DATA_ROOT`.
//! - [`run`]: Runs background service units (`relay-receive`, `relay-worker`,
//!   `inbox-receive`, `inbox-deposit`, `cloud-payloads`, or `all`) using Tokio 1 and
//!   `tokio_util::sync::CancellationToken`, blocking on signals/long-polls with zero idle polling.
//!
//! ## Integration with `file-transfer` / C05
//! C05 handles Tailscale direct TCP transfer, LAN/Tailscale discovery beacons, peer pairing,
//! and direct chat. Host routers delegate commands for which [`handles_command`] returns `true`
//! to [`execute`].

pub mod assistant_sync;
pub mod commands;
pub mod context;
pub mod http_util;
pub mod models;
pub mod openlist_accounts;
pub mod openlist_runtime;
pub mod openlist_setup;
pub mod public_inbox;
pub mod public_relay;
pub mod quark_share;
pub mod redact;
pub mod secrets;
pub mod stores;
pub mod validation;
pub mod webdav;
pub mod xml;

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use commands::{HANDLED_COMMANDS, command_descriptors, handles_command};
pub use context::{
    CloudContext, DownloadPublisher, RuntimeOverrides, get_or_create_context, register_context,
    remove_context,
};
pub use models::CommandDescriptor;
pub use secrets::{MemorySecretStore, OsSecretStore, SecretStore};

/// Executes a cloud/OpenList/relay/assistant command scoped to `root` (`MPT_DATA_ROOT`).
///
/// Pure inspection commands (`cloud.accounts.inspect`, `assistant.inspect`,
/// `assistant.preferences.inspect`, `assistant.storage.inspect`, `assistant.link.preview`)
/// perform zero network I/O and do not rely on any live installation.
pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    let ctx = get_or_create_context(root);
    commands::execute_in_context(&ctx, command, args).await
}

/// Runs a long-lived background service unit scoped to `root` (`MPT_DATA_ROOT`).
///
/// Supported units:
/// - `"relay-receive"` (or `"transfer-cloud.relay-receive"`)
/// - `"relay-worker"` (or `"transfer-cloud.relay-worker"`)
/// - `"inbox-receive"` (or `"transfer-cloud.inbox-receive"`)
/// - `"inbox-deposit"` (or `"transfer-cloud.inbox-deposit"`)
/// - `"cloud-payloads"` (or `"transfer-cloud.cloud-payloads"`)
/// - `"all"` / `"transfer-cloud"` / `"file-transfer-cloud"`
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    let ctx = get_or_create_context(&root);
    commands::run_unit(ctx, &unit, cancel).await
}
