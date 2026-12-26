//! Pure-Rust macOS WKWebView host entry point (`NSWindow`, `WKWebView`, isolated cloud login).
//!
//! Replaces the legacy Objective-C `macos_wkwebview.m` with native Rust built on
//! `objc2`, `objc2-app-kit`, `objc2-foundation`, `block2`, and `dispatch2`.

#[path = "macos_cloud_login.rs"]
mod macos_cloud_login;
#[path = "macos_objc.rs"]
mod macos_objc;
#[path = "macos_surface.rs"]
mod macos_surface;

pub(crate) use macos_cloud_login::run_cloud_login;
pub(crate) use macos_surface::run_surface;
