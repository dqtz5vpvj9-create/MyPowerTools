//! Verification and Windows client for the MyPowerTools maintenance service.
pub mod package;
pub mod policy;

#[cfg(windows)]
mod windows;

/// Read-only query. Validates the protected enrollment, its owner, the
/// service registration, and the signature of any replacement image.
#[cfg(windows)]
pub fn is_enrolled() -> bool {
    windows::verified_sequence().is_ok()
}

#[cfg(windows)]
pub fn update_enrolled(root: &std::path::Path) -> anyhow::Result<()> {
    windows::apply_signed_update(root)
}

#[cfg(windows)]
pub fn run_cli() -> i32 {
    windows::entry()
}
