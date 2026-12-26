pub mod config;
pub mod net;
pub mod service;

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use config::{
    DdnsConfig, DdnsState, LoadedConfig, MAX_WATCH_BACKOFF, compute_backoff, load_config,
    redact_sensitive, resolve_config_path,
};
pub use net::{
    AdapterAddress, AdapterProvider, NetworkAdapter, parse_strict_ipv4, select_adapter_ipv4,
};
pub use service::{
    DNSPOD_TIMEOUT, DdnsEndpoints, DdnsRuntime, PUBLIC_IP_TIMEOUT, UNIT_ID, UpdateOptions,
    WatchOptions, execute_with, execute_with_cancel, run_with, run_with_options,
};

/// Executes a one-shot DDNS command (`status`, `list`, `update`) rooted at `MPT_DATA_ROOT`.
pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    let runtime = DdnsRuntime::production()?;
    service::execute_with(root, command, args, &runtime).await
}

/// Runs the resident `ddns.service` watch loop until `cancel` is triggered.
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    let runtime = DdnsRuntime::production()?;
    service::run_with(root, unit, cancel, &runtime).await
}
