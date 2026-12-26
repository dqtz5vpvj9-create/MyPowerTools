//! Rust implementation of MyPowerTools ADB Forwarder (`adb-forwarder`).
//!
//! Feature layout:
//! - `backend` (default): async command dispatch (`execute`), background maintenance service (`run`),
//!   configuration/settings/workflow/broker-request stores, and cross-platform process adapters.
//! - `ui`: native Simplified Chinese CPUI 0.4.3 interface (`ui::Page`) with minimal dependencies.

#[cfg(feature = "backend")]
pub mod broker;
#[cfg(feature = "backend")]
pub mod commands;
#[cfg(feature = "backend")]
pub mod config;
#[cfg(feature = "backend")]
pub mod encoding;
#[cfg(feature = "backend")]
pub mod model;
#[cfg(feature = "backend")]
pub mod process;
#[cfg(feature = "backend")]
pub mod redact;
#[cfg(feature = "backend")]
pub mod service;
#[cfg(feature = "backend")]
pub mod time_util;
#[cfg(feature = "backend")]
pub mod workflow;

#[cfg(feature = "ui")]
pub mod ui;

#[cfg(feature = "backend")]
pub async fn execute(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    commands::execute(root, command, args).await
}

#[cfg(feature = "backend")]
pub async fn execute_with_cancel(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<serde_json::Value> {
    commands::execute_with_cancel(root, command, args, cancel).await
}

#[cfg(feature = "backend")]
pub async fn run(
    root: std::path::PathBuf,
    unit: String,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    service::run(root, unit, cancel).await
}
