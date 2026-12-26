//! SmartBird Thermostat crate for MyPowerTools (C15).
//!
//! Exports:
//! - `execute(root, command, args)` behind feature `backend` (default).
//! - `run(root, unit, cancel)` behind feature `backend` (default).
//! - `ui::Page` behind feature `ui` (`cpui = "=0.4.3"`).

mod common;

#[cfg(feature = "backend")]
mod commands;
#[cfg(feature = "backend")]
pub mod model;
#[cfg(feature = "backend")]
mod probe;
#[cfg(feature = "backend")]
mod process;
#[cfg(feature = "backend")]
mod redaction;
#[cfg(feature = "backend")]
mod service;
#[cfg(feature = "backend")]
mod state;
#[cfg(feature = "backend")]
mod store;

#[cfg(feature = "ui")]
pub mod ui;

/// Executes a SmartBird Thermostat command against `root` (`MPT_DATA_ROOT`).
#[cfg(feature = "backend")]
pub async fn execute(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    commands::execute(root, command, args).await
}

/// Runs a named SmartBird background unit until `cancel` is triggered.
///
/// SmartBird Thermostat performs no autonomous background polling when idle; this unit
/// validates and prepares per-root state without network calls and waits for cancellation.
#[cfg(feature = "backend")]
pub async fn run(
    root: std::path::PathBuf,
    unit: String,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    commands::run(root, unit, cancel).await
}

#[cfg(all(test, feature = "backend"))]
mod tests;
