pub const MEM_UNIT_ID: &str = "xbrd.mem.service";
pub const CODEX_UNIT_ID: &str = "xbrd.codex-quota.service";
pub const MEM_SOURCE_ID: &str = "quota.mem";
pub const CODEX_SOURCE_ID: &str = "quota.codex";
pub mod ui_model;
#[cfg(feature = "ui")]
pub mod ui;
#[cfg(feature = "backend")]
include!("backend.rs");
