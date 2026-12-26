pub mod model;
pub mod redact;
pub mod transforms;
pub mod yaml;

#[cfg(feature = "backend")]
pub mod executor;
#[cfg(feature = "backend")]
pub mod service;
#[cfg(feature = "backend")]
pub mod store;

#[cfg(feature = "ui")]
pub mod ui;

#[cfg(feature = "backend")]
pub async fn execute(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    service::execute(root, command, args).await
}

#[cfg(feature = "backend")]
pub async fn run(
    root: std::path::PathBuf,
    unit: String,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    service::run(root, unit, cancel).await
}
