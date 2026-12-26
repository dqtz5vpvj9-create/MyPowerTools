//! MyPowerTools Local Lag Cleaner (`mpt-local-lag-cleaner`).
//!
//! Exports:
//! - Backend (`feature = "backend"`, enabled by default): `execute`, `run`, and core modules.
//! - Native CPUI UI (`feature = "ui"`): `ui::Page`.

pub mod models;
pub mod time_util;

#[cfg(feature = "backend")]
pub mod audit;
#[cfg(feature = "backend")]
pub mod broker_bridge;
#[cfg(feature = "backend")]
pub mod cleanup;
#[cfg(feature = "backend")]
pub mod crypto_util;
#[cfg(feature = "backend")]
pub mod findings;
#[cfg(feature = "backend")]
pub mod mcp;
#[cfg(feature = "backend")]
pub mod parsers;
#[cfg(feature = "backend")]
pub mod providers;
#[cfg(feature = "backend")]
pub mod report;
#[cfg(feature = "backend")]
pub mod service;
#[cfg(feature = "backend")]
pub mod state;
#[cfg(feature = "backend")]
pub mod trend;

#[cfg(all(feature = "backend", windows))]
mod win_ffi;
#[cfg(all(feature = "backend", windows))]
mod win_probes;

#[cfg(feature = "backend")]
pub use service::{KNOWN_COMMANDS, execute, execute_with_broker, run};

#[cfg(feature = "ui")]
pub mod ui;

#[cfg(test)]
mod tests;
