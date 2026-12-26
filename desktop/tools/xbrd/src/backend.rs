pub mod codex_quota;
pub mod control;
pub mod mem;
pub mod publisher;
pub mod reset_mail;
pub mod service;
pub mod settings;
pub mod time_util;



use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use control::{DEFAULT_CODEX_CONTROL_PORT, DEFAULT_MEM_CONTROL_PORT};
pub use service::{ExecuteContext, ExecuteOverrides, execute_with, execute_with_context};

/// Executes a known XBRD command rooted at `MPT_DATA_ROOT`.
pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    service::execute_with(root, command, args, ExecuteOverrides::default()).await
}

/// Runs a resident XBRD service unit (`xbrd.mem.service` or `xbrd.codex-quota.service`)
/// until `cancel` is triggered.
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    service::run_unit(root, unit, cancel).await
}
