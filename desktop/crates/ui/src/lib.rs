//! Reusable CPUI-native component library for MyPowerTools.
//!
//! `mpt-ui` adapts `ui/design-tokens.json` into a compact, high-contrast native productivity
//! design system built directly on [`cpui`] (`=0.4.3`):
//!
//! - Neutral cool gray/blue surfaces with thin 1 px hairline borders
//! - Restrained cobalt accent in both light and dark modes
//! - WCAG AA (>= 4.5:1) contrast verified by unit tests across all palette pairs
//! - Tight typography, spacing, and control-height hierarchy
//! - Hover, active, and keyboard focus styling
//! - Safe, self-contained Markdown parsing and rendering (safe URL schemes, code blocks, tables)
//!
//! # Quick start
//!
//! ```no_run
//! use cpui::{App, Options, Ui};
//! use mpt_ui::{StatusKind, ToolHeader, theme, tool_header_simple};
//!
//! struct Demo;
//!
//! impl App for Demo {
//!     fn ui(&mut self, ui: &mut Ui<'_>) {
//!         tool_header_simple(
//!             ui,
//!             ToolHeader::new("Clipboard History")
//!                 .subtitle("Recent copied items")
//!                 .status(StatusKind::Running),
//!         );
//!     }
//! }
//!
//! let options = Options::new("MyPowerTools UI").themes(theme(false), theme(true));
//! cpui::run(options, Demo).unwrap();
//! ```

pub mod command;
pub mod feedback;
pub mod layout;
pub mod markdown;
pub mod nav;
pub mod status;
pub mod tokens;

pub use command::{CommandResult, command_result_row};
pub use feedback::{
    BannerKind, BannerOutcome, BannerSpec, EmptyOutcome, EmptyState, clamp_progress, empty_state,
    inline_banner, inline_error, inline_info, inline_success, inline_warning, loading_inline,
    loading_skeleton_rows, loading_state, progress_bar, progress_row,
};
pub use layout::{
    CardStyle, ConfirmCancel, ConfirmOutcome, SimpleRow, ToolHeader, card, confirm_cancel,
    key_value_row, section_heading, section_heading_with_action, simple_row, surface_card, toolbar,
    toolbar_group, toolbar_spacer, tool_header, tool_header_simple,
};
pub use markdown::{
    MAX_MARKDOWN_NESTING, MarkdownBlock, MarkdownDoc, MarkdownEvent, MarkdownInline,
    MarkdownListItem, MarkdownOptions, SafeUrl, SafeUrlKind, TableAlignment, markdown_view,
    markdown_view_doc, markdown_view_with_options, parse_markdown, sanitize_url,
};
pub use nav::{
    SidebarRow, sidebar_action_row, sidebar_panel, sidebar_row, sidebar_section_label,
};
pub use status::{
    StatusKind, StatusTone, count_pill, status_badge, status_badge_with_label, status_dot,
    tone_badge,
};
pub use tokens::{
    Palette, TOKENS_VERSION, contrast_ratio, layout as layout_tokens, motion, palette, palette_of,
    radius, readable_on, relative_luminance, spacing, theme, typography,
};
