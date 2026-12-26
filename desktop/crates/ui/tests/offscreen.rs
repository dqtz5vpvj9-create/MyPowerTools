//! Deterministic Offscreen rendering and interaction tests for `mpt-ui`.

use cpui::{App, Context, IconName, Offscreen, Rect, Ui};
use mpt_ui::{
    CardStyle, CommandResult, ConfirmCancel, EmptyState, MarkdownOptions, SidebarRow, SimpleRow,
    StatusKind, StatusTone, ToolHeader, card, command_result_row, confirm_cancel, empty_state,
    inline_error, inline_warning, key_value_row, loading_inline, loading_skeleton_rows,
    loading_state, markdown_view_with_options, progress_row, section_heading, sidebar_panel,
    sidebar_row, sidebar_section_label, simple_row, status_badge, surface_card, theme, tool_header,
    toolbar, toolbar_group, toolbar_spacer,
};

fn argb_rgb(pixel: u32) -> (u8, u8, u8) {
    (
        ((pixel >> 16) & 0xff) as u8,
        ((pixel >> 8) & 0xff) as u8,
        (pixel & 0xff) as u8,
    )
}

fn click_rect(
    ctx: &mut Context,
    target: &mut Offscreen,
    app: &mut impl App,
    rect: Rect,
) {
    let center = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
    ctx.input.pointer = Some(center);
    ctx.input.pressed = true;
    ctx.frame(target, app);

    ctx.input.pointer = Some(center);
    ctx.input.released = true;
    ctx.frame(target, app);
}

#[derive(Default)]
struct FullScreenApp {
    page: usize,
    command_clicked: bool,
    empty_primary: bool,
    confirmed: bool,
    cancelled: bool,
    sidebar_second_rect: Rect,
    command_rect: Rect,
}

impl App for FullScreenApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.row().fill().gap(0).items_stretch().children(|ui| {
            sidebar_panel(ui, 180.0, |ui| {
                sidebar_section_label(ui, "TOOLS");
                sidebar_row(
                    ui,
                    &mut self.page,
                    0,
                    SidebarRow::new("Overview")
                        .icon(IconName::Home)
                        .count(7),
                );
                self.sidebar_second_rect = sidebar_row(
                    ui,
                    &mut self.page,
                    1,
                    SidebarRow::new("Diagnostics")
                        .icon(IconName::Wrench)
                        .count(2)
                        .status(StatusKind::Degraded),
                )
                .rect();
            });

            ui.column().fill().gap(0).children(|ui| {
                tool_header(
                    ui,
                    ToolHeader::new("System Panel")
                        .subtitle("Compact native desktop surface")
                        .icon(IconName::Layers)
                        .status(StatusKind::Running),
                    |ui| {
                        ui.button("Refresh").outline().small();
                    },
                );

                ui.scroll().fill().p(12).gap(10).children(|ui| {
                    toolbar(ui, |ui| {
                        toolbar_group(ui, |ui| {
                            status_badge(ui, StatusKind::Running);
                            status_badge(ui, StatusKind::Error);
                            status_badge(ui, StatusKind::NotConfigured);
                        });
                        toolbar_spacer(ui);
                        loading_inline(ui, "Synced");
                    });

                    section_heading(ui, "Overview", Some("Cards, rows, and feedback states."));
                    card(ui, CardStyle::Default, |ui| {
                        key_value_row(ui, "State", "Ready", true);
                        simple_row(
                            ui,
                            SimpleRow::new("Clipboard")
                                .description("24 items stored")
                                .icon(IconName::Clipboard)
                                .badge("Active", StatusTone::Success),
                            |ui| {
                                ui.button("Open").ghost().small();
                            },
                        );
                        progress_row(ui, "Indexing", Some("50%"), Some(0.5));
                    });

                    surface_card(ui, |ui| {
                        let cmd_resp = command_result_row(
                            ui,
                            CommandResult::new("Open Settings")
                                .subtitle("Configure theme and shortcuts")
                                .icon(IconName::Settings)
                                .category("App")
                                .shortcut("Ctrl+,")
                                .selected(true),
                        );
                        self.command_rect = cmd_resp.rect();
                        if cmd_resp.clicked() {
                            self.command_clicked = true;
                        }
                    });

                    inline_warning(ui, Some("Heads up"), "Disk usage exceeded 80%.");
                    inline_error(ui, Some("Sync error"), "Timeout connecting to host.");
                    loading_state(ui, "Refreshing", Some("Waiting for worker response"));
                    loading_skeleton_rows(ui, 2);

                    let empty = empty_state(
                        ui,
                        EmptyState::new("Nothing queued")
                            .description("New tasks will show up here.")
                            .icon(IconName::Inbox)
                            .action("Create"),
                    );
                    if empty.primary_clicked {
                        self.empty_primary = true;
                    }

                    let outcome = confirm_cancel(ui, ConfirmCancel::new("Save", "Cancel"));
                    self.confirmed |= outcome.confirmed;
                    self.cancelled |= outcome.cancelled;
                });
            });
        });
    }
}

#[test]
fn offscreen_renders_light_and_dark_themes_distinctly() {
    let mut light_target = Offscreen::new(900.0, 720.0, 1.0).unwrap();
    let mut light_ctx = Context::new(theme(false));
    let mut light_app = FullScreenApp::default();
    let light_out = light_ctx.frame(&mut light_target, &mut light_app);
    assert!(light_out.drawn);

    let mut dark_target = Offscreen::new(900.0, 720.0, 1.0).unwrap();
    let mut dark_ctx = Context::new(theme(true));
    let mut dark_app = FullScreenApp::default();
    let dark_out = dark_ctx.frame(&mut dark_target, &mut dark_app);
    assert!(dark_out.drawn);

    let light_snap = light_target.snapshot();
    let dark_snap = dark_target.snapshot();
    assert_eq!((light_snap.width, light_snap.height), (900, 720));
    assert_eq!((dark_snap.width, dark_snap.height), (900, 720));
    assert_ne!(
        light_snap.pixels, dark_snap.pixels,
        "light and dark frames must render distinct pixels"
    );

    // Light sidebar background is bright; dark sidebar background is deep gray-blue.
    let (lr, lg, lb) = argb_rgb(light_snap.pixels[0]);
    let (dr, dg, db) = argb_rgb(dark_snap.pixels[0]);
    assert!(
        u16::from(lr) + u16::from(lg) + u16::from(lb) > 600,
        "expected bright light-mode corner, got ({lr}, {lg}, {lb})"
    );
    assert!(
        u16::from(dr) + u16::from(dg) + u16::from(db) < 150,
        "expected dark-mode corner, got ({dr}, {dg}, {db})"
    );
}

#[test]
fn offscreen_sidebar_and_command_row_interactions_fire() {
    let mut target = Offscreen::new(900.0, 720.0, 1.0).unwrap();
    let mut ctx = Context::new(theme(false));
    let mut app = FullScreenApp::default();

    ctx.frame(&mut target, &mut app);
    assert!(app.sidebar_second_rect.w > 0.0 && app.sidebar_second_rect.h > 0.0);
    assert!(app.command_rect.w > 0.0 && app.command_rect.h > 0.0);

    let rect=app.sidebar_second_rect;
    click_rect(&mut ctx,&mut target,&mut app,rect);
    assert_eq!(app.page, 1);

    let rect=app.command_rect;
    click_rect(&mut ctx,&mut target,&mut app,rect);
    assert!(app.command_clicked);
}

struct MarkdownApp {
    source: &'static str,
    last_link: Option<String>,
    last_copied: Option<String>,
    body_rect: Rect,
}

impl App for MarkdownApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let (_, resp) = ui
            .column()
            .w_fill()
            .p(16)
            .children_with_response(|ui| {
                let ev = markdown_view_with_options(
                    ui,
                    self.source,
                    MarkdownOptions {
                        show_copy_code_button: true,
                        show_blocked_link_notice: true,
                        compact: false,
                        selectable: false,
                    },
                );
                if let Some(url) = ev.link_clicked {
                    self.last_link = Some(url.as_str().to_owned());
                }
                if let Some(code) = ev.copied_code {
                    self.last_copied = Some(code);
                }
            });
        self.body_rect = resp.rect();
    }
}

#[test]
fn offscreen_markdown_renders_tables_code_and_blocks_unsafe_links() {
    let rich_md = "\
# Heading

Paragraph with **bold**, *italic*, and `code`.

| Key | Value |
| :--- | ---: |
| Theme | Cobalt |
| Mode | Compact |

```rust
println!(\"hello\");
```
";
    let mut target = Offscreen::new(640.0, 480.0, 1.0).unwrap();
    let mut ctx = Context::new(theme(false));
    let mut app = MarkdownApp {
        source: rich_md,
        last_link: None,
        last_copied: None,
        body_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
    };
    let out = ctx.frame(&mut target, &mut app);
    assert!(out.drawn);
    assert!(app.body_rect.h > 80.0);

    // Ensure unsafe link never triggers a link_clicked event when clicked directly.
    let mut unsafe_target = Offscreen::new(400.0, 120.0, 1.0).unwrap();
    let mut unsafe_ctx = Context::new(theme(false));
    let mut unsafe_app = MarkdownApp {
        source: "[click me](javascript:alert(1))",
        last_link: None,
        last_copied: None,
        body_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
    };
    unsafe_ctx.frame(&mut unsafe_target, &mut unsafe_app);
    click_rect(
        &mut unsafe_ctx,
        &mut unsafe_target,
        &mut unsafe_app,
        Rect::new(20.0, 18.0, 60.0, 16.0),
    );
    assert!(
        unsafe_app.last_link.is_none(),
        "unsafe javascript: link must never emit link_clicked"
    );

    // Ensure safe link emits link_clicked when clicked directly.
    let mut safe_target = Offscreen::new(400.0, 120.0, 1.0).unwrap();
    let mut safe_ctx = Context::new(theme(false));
    let mut safe_app = MarkdownApp {
        source: "[OpenDocs](https://example.com/docs)",
        last_link: None,
        last_copied: None,
        body_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
    };
    safe_ctx.frame(&mut safe_target, &mut safe_app);
    let safe_mid_y = 16.0 + (safe_app.body_rect.h - 32.0).max(16.0) / 2.0;
    click_rect(
        &mut safe_ctx,
        &mut safe_target,
        &mut safe_app,
        Rect::new(26.0, safe_mid_y - 4.0, 24.0, 8.0),
    );
    assert_eq!(
        safe_app.last_link.as_deref(),
        Some("https://example.com/docs")
    );
}
