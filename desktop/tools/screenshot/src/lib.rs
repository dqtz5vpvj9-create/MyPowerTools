//! MyPowerTools Screenshot module (`screenshot`).
//!
//! Discovers and manages external screenshot programs (Snow Shot / Flameshot / 快咔),
//! triggers captures via CLI (`gui`) or Snow Shot's configured hotkey, installs verified
//! official Snow Shot builds on explicit user request, and compresses local images.

#[cfg(any(feature = "backend", feature = "ui"))]
pub mod annotate;
#[cfg(feature = "backend")]
mod backend;
#[cfg(feature = "backend")]
pub mod capture;
#[cfg(feature = "backend")]
pub mod clipboard;
#[cfg(feature = "backend")]
pub mod compress;
#[cfg(feature = "backend")]
pub mod installer;
#[cfg(feature = "ui")]
pub mod overlay;
#[cfg(feature = "backend")]
pub mod platform;
#[cfg(feature = "backend")]
pub mod resolver;
#[cfg(feature = "backend")]
pub mod session;
#[cfg(feature = "backend")]
pub mod settings;
#[cfg(feature = "backend")]
pub mod shortcut;

#[cfg(feature = "ui")]
pub mod ui;

/// Executes a `screenshot` command against the given `MPT_DATA_ROOT` directory.
#[cfg(feature = "backend")]
pub async fn execute(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    backend::execute(root, command, args).await
}

/// Manages resident lifecycle for `screenshot` without idle polling. Stops only the
/// process launched by this module when `cancel` is triggered.
#[cfg(feature = "backend")]
pub async fn run(
    root: std::path::PathBuf,
    unit: String,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    backend::run(root, unit, cancel).await
}
