//! MyPowerTools Remote Notifications (Rust rewrite).
//!
//! - Feature `backend` (default): exports [`execute`], [`run`], and the storage,
//!   signed-pull, notification delivery, and service control modules.
//! - Feature `ui`: exports [`ui::Page`], a compact Chinese native `cpui = "=0.4.3"`
//!   surface emitting `(command, args)` without performing network I/O on paint.

pub mod markdown;
pub mod model;

#[cfg(feature = "backend")]
pub mod notifications;
#[cfg(feature = "backend")]
pub mod poller;
#[cfg(feature = "backend")]
pub mod service;
#[cfg(feature = "backend")]
pub mod settings;
#[cfg(feature = "backend")]
pub mod store;

#[cfg(feature = "ui")]
pub mod ui;

#[cfg(feature = "backend")]
pub use service::{
    NotificationEvent, NotificationEventItem, NotificationEventSubscription, execute, run,
    subscribe_events,
};
