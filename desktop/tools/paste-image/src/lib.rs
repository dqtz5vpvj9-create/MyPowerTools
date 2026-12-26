//! MyPowerTools Paste Image module (`paste-image`).
//!
//! Reads a clipboard image as PNG, uploads it over OpenSSH without spawning a console window,
//! replaces the clipboard with the remote path, records bounded local history/previews, and
//! optionally sends a configurable paste shortcut to the foreground application.

#[cfg(feature = "backend")]
mod backend;
#[cfg(feature = "backend")]
pub mod clipboard;
#[cfg(feature = "backend")]
pub mod history;
#[cfg(feature = "backend")]
pub mod redact;
#[cfg(feature = "backend")]
pub mod settings;
#[cfg(feature = "backend")]
pub mod shortcut;
#[cfg(feature = "backend")]
pub mod ssh;

#[cfg(feature = "ui")]
pub mod ui;

/// Executes a `paste-image` command against the given `MPT_DATA_ROOT` directory.
#[cfg(feature = "backend")]
pub async fn execute(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    backend::execute(root, command, args).await
}

/// Optional background lifecycle entry point (waits idly until cancelled and aborts any
/// active upload for `root`). `paste-image` does not poll when idle.
#[cfg(feature = "backend")]
pub async fn run(
    root: std::path::PathBuf,
    unit: String,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    backend::run(root, unit, cancel).await
}
