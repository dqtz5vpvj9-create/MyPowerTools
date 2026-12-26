//! Native Chinese CPUI interface and pure state/command models for the
//! MyPowerTools file-transfer tool.
//!
//! Host integration builds with the default `ui` feature and drives
//! [`ui::Page::show`] with the latest command JSON snapshot annotated with
//! `_command`, `_route`, `_error`, and `_busy` keys.

pub mod commands;
pub mod model;
pub mod preview;
pub mod qr;

#[cfg(feature = "ui")]
pub mod ui;
