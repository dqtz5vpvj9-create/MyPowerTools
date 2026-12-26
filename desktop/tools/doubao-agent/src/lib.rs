//! Doubao Computer Use module, controller service unit, and optional CPUI view for MyPowerTools.

pub mod constants;

#[cfg(feature = "backend")]
pub mod ipc;

#[cfg(feature = "backend")]
pub mod models;

#[cfg(feature = "backend")]
pub mod platform;

#[cfg(feature = "backend")]
pub mod redact;

#[cfg(feature = "backend")]
pub mod service;

#[cfg(feature = "backend")]
pub mod settings;

#[cfg(feature = "backend")]
pub mod state;

#[cfg(feature = "ui")]
pub mod ui;

/// Executes a Doubao Agent command against the supplied `MPT_DATA_ROOT`.
///
/// `doubao-agent.snapshot.local` performs zero network requests and zero writes, making it
/// safe for initial page paint. All runtime mutations and remote/API calls require explicit
/// user commands.
#[cfg(feature = "backend")]
pub async fn execute(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let env = service::ServiceEnv::production(root)?;
    service::execute_with_env(&env, command, args).await
}

/// Executes a Doubao Agent command with a caller-supplied disconnect cancellation token.
///
/// Cancelling `cancel` or dropping the returned future aborts active task streams and rolls
/// back in-flight controller operations under the cancel-on-disconnect policy.
#[cfg(feature = "backend")]
pub async fn execute_cancelable(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<serde_json::Value> {
    let env = service::ServiceEnv::production(root)?;
    service::execute_with_env_cancelable(&env, command, args, cancel).await
}

/// Runs the `doubao-agent.controller.service` supervision unit until `cancel` is triggered.
///
/// When no owned processes are active and no recovery is pending, the loop blocks with zero
/// polling overhead.
#[cfg(feature = "backend")]
pub async fn run(
    root: std::path::PathBuf,
    unit: String,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    ipc::run_controller(root, unit, cancel).await
}
