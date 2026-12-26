//! ScreenEase tool crate for MyPowerTools (Windows & macOS).
//!
//! - Default feature `backend` exports [`execute`] and [`run`] along with display drivers,
//!   gamma ramp math, persistent state store, legacy importers, and safe test adapters.
//! - Feature `ui` enables [`ui::Page`] built with CPUI `=0.4.3`.

pub mod shared;

#[cfg(feature = "backend")]
pub mod display;
#[cfg(feature = "backend")]
pub mod gamma;
#[cfg(feature = "backend")]
pub mod integration;
#[cfg(feature = "backend")]
pub mod legacy;
#[cfg(all(feature = "backend", target_os = "macos"))]
mod platform_macos;
#[cfg(all(feature = "backend", windows))]
mod platform_windows;
#[cfg(feature = "backend")]
pub mod runtime;
#[cfg(feature = "backend")]
pub mod state;

#[cfg(feature = "ui")]
pub mod ui;

#[cfg(all(test, feature = "backend"))]
mod tests;

#[cfg(feature = "backend")]
pub use runtime::{execute, run, ScreenEaseRuntime};
