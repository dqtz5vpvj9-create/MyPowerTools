//! MyPowerTools NSSM Service Manager (`mpt-nssm-manager`).
//!
//! Compatibility baseline: `nssm-2.24-101-g897c7ad`.
//!
//! - Read-only SCM/Registry queries run on Windows without elevation and return safe
//!   non-Windows diagnostics elsewhere.
//! - All mutating operations (`install`, `apply`, `remove`, `control`, `migrate`,
//!   `rollback`, `registry-set`, `registry-reset`, `imagepath`) strictly route through
//!   the Elevated Broker approval contract. No command ever mutates SCM or Registry directly.
//! - The optional `ui` feature exposes a compact native Chinese CPUI (`=0.4.3`) page.

pub mod crypto;
pub mod models;
pub mod preview;
pub mod settings;
pub mod validation;

#[cfg(feature = "backend")]
pub mod backend;
#[cfg(feature = "backend")]
pub mod broker;
#[cfg(feature = "backend")]
pub mod double_null;
#[cfg(feature = "backend")]
pub mod state;
#[cfg(feature = "backend")]
pub mod time_iso;
#[cfg(all(feature = "backend", windows))]
pub mod win_native;

#[cfg(feature = "ui")]
pub mod ui;

#[cfg(feature = "backend")]
pub use backend::{execute, run};
