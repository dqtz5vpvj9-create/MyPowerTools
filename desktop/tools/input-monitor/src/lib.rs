//! MyPowerTools Input Monitor crate.
//!
//! Exports:
//! - With feature `backend` (default): `execute`, `run`, and core domain modules.
//! - With feature `ui`: `ui::Page` native CPUI dashboard and full-screen rest overlay.

#[cfg(feature = "backend")]
pub mod aggregator;
#[cfg(feature = "backend")]
pub mod categories;
#[cfg(feature = "backend")]
pub mod db;
#[cfg(feature = "backend")]
pub mod events;
#[cfg(feature = "backend")]
pub mod fatigue;
#[cfg(feature = "backend")]
pub mod host;
#[cfg(feature = "backend")]
pub mod models;
#[cfg(feature = "backend")]
pub mod platform;
#[cfg(feature = "backend")]
pub mod sampler;
#[cfg(feature = "backend")]
pub mod settings;
#[cfg(feature = "backend")]
pub mod stats;

#[cfg(feature = "ui")]
pub mod ui;

#[cfg(feature = "backend")]
pub use events::{
    CompletionSoundInfo, EventSubscription, InputMonitorEvent, InputMonitorEventKind,
    REST_WINDOW_ID, RestDismissReason,
};
#[cfg(feature = "backend")]
pub use host::{execute, run, subscribe};
