//! Documented showcase demonstrating all `mpt-ui` components in light and dark modes.
//!
//! Run with:
//! ```text
//! cargo run --manifest-path desktop/crates/ui/Cargo.toml --example showcase
//! ```

use cpui::{App, IconName, Options, Ui};
use mpt_ui::{
    CardStyle, CommandResult, ConfirmCancel, EmptyState, SidebarRow, SimpleRow, StatusKind,
    StatusTone, ToolHeader, card, command_result_row, confirm_cancel, empty_state, inline_error,
    inline_warning, key_value_row, loading_inline, loading_state, markdown_view, progress_row,
    section_heading, sidebar_panel, sidebar_row, sidebar_section_label, simple_row, status_badge,
    surface_card, theme, tool_header, toolbar, toolbar_group, toolbar_spacer,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Commands,
    Markdown,
    States,
}

struct Showcase {
    dark: bool,
    page: Page,
    selected_command: usize,
    last_event: String,
    upload_progress: f64,
    show_empty: bool,
}

impl Default for Showcase {
    fn default() -> Self {
        Self {
            dark: false,
            page: Page::Overview,
            selected_command: 0,
            last_event: "Ready".to_owned(),
            upload_progress: 0.64,
            show_empty: false,
        }
    }
}

const SAMPLE_MARKDOWN: &str = "\
# Release Notes

Compact, native formatting with **strong emphasis**, *italic notes*, ~~deprecated flags~~, and `inline_code`.

- [x] Neutral gray/blue palette with cobalt accent
- [x] Verified WCAG AA contrast ratios
- [ ] Review plugin documentation

> Read the [project docs](https://example.com/docs) or contact <mailto:support@example.com>.
> Unsafe scheme test: [blocked link](javascript:alert(1)).

```rust
let ui_theme = mpt_ui::theme(false);
assert!(!ui_theme.is_dark());
```

| Module | Status | Notes |
| :--- | :---: | ---: |
| `tokens` | Ready | Adapted `design-tokens.json` |
| `markdown` | Ready | Safe links & aligned tables |
| `nav` | Ready | Icons, counts & active bar |
";

impl Showcase {
    fn render_overview(&mut self, ui: &mut Ui<'_>) {
        section_heading(
            ui,
            "Service Status",
            Some("Compact cards, hairline borders, and semantic status badges."),
        );
        ui.row().w_fill().gap(10).items_stretch().children(|ui| {
            card(ui, CardStyle::Default, |ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("Background Broker").font_semibold();
                    status_badge(ui, StatusKind::Running);
                });
                key_value_row(ui, "Profile", "compact-native", true);
                key_value_row(ui, "Tokens", mpt_ui::TOKENS_VERSION, true);
            });
            card(ui, CardStyle::Subtle, |ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("Sync Worker").font_semibold();
                    status_badge(ui, StatusKind::Starting);
                });
                progress_row(
                    ui,
                    "Indexing local cache",
                    Some("128 of 200 items"),
                    Some(self.upload_progress),
                );
            });
        });

        surface_card(ui, |ui| {
            section_heading(ui, "Recent Items", None);
            let (_, row_resp) = simple_row(
                ui,
                SimpleRow::new("Paste Image")
                    .description("Capture clipboard images straight to disk.")
                    .icon(IconName::Image)
                    .badge("Enabled", StatusTone::Success),
                |ui| {
                    if ui.button("Open").outline().small().clicked() {
                        self.last_event = "Opened Paste Image".to_owned();
                    }
                },
            );
            if row_resp.clicked() {
                self.last_event = "Selected Paste Image row".to_owned();
            }
            let (_, warn_resp) = simple_row(
                ui,
                SimpleRow::new("Remote Notifications")
                    .description("Endpoint pending verification.")
                    .icon(IconName::Bell)
                    .badge("Degraded", StatusTone::Warning),
                |ui| {
                    status_badge(ui, StatusKind::Degraded);
                },
            );
            if warn_resp.clicked() {
                self.last_event = "Selected Remote Notifications row".to_owned();
            }
        });

        let outcome = confirm_cancel(
            ui,
            ConfirmCancel::new("Apply changes", "Cancel").confirm_icon(IconName::Check),
        );
        if outcome.confirmed {
            self.last_event = "Confirmed changes".to_owned();
        } else if outcome.cancelled {
            self.last_event = "Cancelled changes".to_owned();
        }
    }

    fn render_commands(&mut self, ui: &mut Ui<'_>) {
        section_heading(
            ui,
            "Quick Commands",
            Some("Keyboard-friendly launcher rows with icon tiles, categories, and shortcuts."),
        );
        surface_card(ui, |ui| {
            let items = [
                CommandResult::new("Toggle Appearance")
                    .subtitle("Switch between light and dark themes")
                    .icon(IconName::Contrast)
                    .category("View")
                    .shortcut("Ctrl+T"),
                CommandResult::new("Inspect Services")
                    .subtitle("View health badges and recent restarts")
                    .icon(IconName::Server)
                    .category("Tools")
                    .badge("Live", StatusTone::Success)
                    .shortcut("Ctrl+S"),
                CommandResult::new("Clear Cache")
                    .subtitle("Remove temporary thumbnails and previews")
                    .icon(IconName::Trash)
                    .category("Maintenance")
                    .badge("Caution", StatusTone::Warning),
            ];
            for (idx, item) in items.into_iter().enumerate() {
                let resp = ui.key(idx, |ui| {
                    command_result_row(ui, item.selected(self.selected_command == idx))
                });
                if resp.clicked() {
                    self.selected_command = idx;
                    self.last_event = format!("Selected command: {}", item.title);
                }
            }
        });
    }

    fn render_markdown(&mut self, ui: &mut Ui<'_>) {
        surface_card(ui, |ui| {
            let event = markdown_view(ui, SAMPLE_MARKDOWN);
            if let Some(url) = event.link_clicked {
                self.last_event = format!("Link clicked: {}", url.as_str());
            }
            if let Some(code) = event.copied_code {
                self.last_event = format!("Copied {} bytes of code", code.len());
            }
        });
    }

    fn render_states(&mut self, ui: &mut Ui<'_>) {
        inline_warning(
            ui,
            Some("Rate limit approaching"),
            "Sync requests are paused briefly before retrying.",
        );
        inline_error(
            ui,
            Some("Connection failed"),
            "Could not reach the configured local endpoint.",
        );
        surface_card(ui, |ui| {
            progress_row(
                ui,
                "Uploading diagnostic bundle",
                Some("Waiting for server acknowledgement"),
                None,
            );
            loading_inline(ui, "Checking updates…");
        });
        if self.show_empty {
            let outcome = empty_state(
                ui,
                EmptyState::new("No matching entries")
                    .description("Adjust the filter criteria or add a new item.")
                    .icon(IconName::Search)
                    .action("Reset filter")
                    .secondary_action("Dismiss"),
            );
            if outcome.primary_clicked {
                self.show_empty = false;
                self.last_event = "Reset empty state filter".to_owned();
            }
        } else {
            surface_card(ui, |ui| {
                loading_state(ui, "Loading tool metrics", Some("Scanning local registry…"));
            });
        }
    }
}

impl App for Showcase {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.row().fill().gap(0).items_stretch().children(|ui| {
            sidebar_panel(ui, 212.0, |ui| {
                sidebar_section_label(ui, "WORKSPACE");
                sidebar_row(
                    ui,
                    &mut self.page,
                    Page::Overview,
                    SidebarRow::new("Overview")
                        .icon(IconName::Home)
                        .count(4),
                );
                sidebar_row(
                    ui,
                    &mut self.page,
                    Page::Commands,
                    SidebarRow::new("Commands")
                        .icon(IconName::Terminal)
                        .count(3),
                );
                sidebar_row(
                    ui,
                    &mut self.page,
                    Page::Markdown,
                    SidebarRow::new("Markdown").icon(IconName::FileMarkdown),
                );
                sidebar_section_label(ui, "DIAGNOSTICS");
                sidebar_row(
                    ui,
                    &mut self.page,
                    Page::States,
                    SidebarRow::new("Feedback States")
                        .icon(IconName::Alert)
                        .status(StatusKind::Degraded),
                );
            });

            ui.column().fill().gap(0).children(|ui| {
                tool_header(
                    ui,
                    ToolHeader::new("MyPowerTools UI")
                        .subtitle("CPUI-native component library showcase")
                        .icon(IconName::Layers)
                        .status(StatusKind::Running),
                    |ui| {
                        let label = if self.dark { "Light" } else { "Dark" };
                        let icon = if self.dark {
                            IconName::Sun
                        } else {
                            IconName::Moon
                        };
                        if ui.button(label).icon(icon).outline().small().clicked() {
                            self.dark = !self.dark;
                            ui.set_theme(theme(self.dark));
                        }
                    },
                );

                ui.scroll().fill().p(16).gap(12).children(|ui| {
                    toolbar(ui, |ui| {
                        toolbar_group(ui, |ui| {
                            if ui.button("Toggle Empty").outline().small().clicked() {
                                self.show_empty = !self.show_empty;
                                self.page = Page::States;
                            }
                            if ui.button("+10% Progress").ghost().small().clicked() {
                                self.upload_progress = (self.upload_progress + 0.1).min(1.0);
                            }
                        });
                        toolbar_spacer(ui);
                        ui.text(&self.last_event).text_sm().muted().truncate();
                    });

                    match self.page {
                        Page::Overview => self.render_overview(ui),
                        Page::Commands => self.render_commands(ui),
                        Page::Markdown => self.render_markdown(ui),
                        Page::States => self.render_states(ui),
                    }
                });
            });
        });
    }
}

fn main() -> Result<(), cpui::Error> {
    let options = Options::new("MyPowerTools UI Showcase")
        .size(980, 680)
        .min_size(640, 440)
        .themes(theme(false), theme(true));
    cpui::run(options, Showcase::default())
}
