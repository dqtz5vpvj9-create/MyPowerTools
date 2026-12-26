//! Full-screen CPUI break reminder overlay and standalone window adapter
//! matching legacy `WindowsRestOverlay` low-luminance palette and UX.
//!
//! Parent CPUI hosts subscribed to `mpt_input_monitor::subscribe` can open a
//! separate `cpui::Window::named(REST_WINDOW_ID)` configured with
//! [`rest_window_options`] hosting [`RestReminderWindow`] whenever
//! `RestReminderRequested` arrives, update countdown via
//! [`RestReminderWindow::update_remaining`], and close the window on
//! `RestReminderDismissed`.

use std::time::{Duration, Instant};

use cpui::{App, Color, IconName, Key, Options, Place, Ui};

use super::format::format_mm_ss;
use super::palette::{
    OVERLAY_BG, OVERLAY_BTN_BORDER, OVERLAY_BTN_FILL, OVERLAY_BTN_TEXT, OVERLAY_ICON_BG,
    OVERLAY_SUBTITLE, OVERLAY_TIME, OVERLAY_TITLE,
};

/// Logical window ID matching `events::REST_WINDOW_ID` on the backend.
pub const REST_WINDOW_ID: &str = "input-monitor.rest-overlay";

/// Action emitted by the break reminder overlay or standalone window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RestReminderAction {
    #[default]
    None,
    /// User pressed Esc or clicked skip; host should invoke `input-monitor.skip`.
    Skip,
    /// User paused break reminders from the overlay; host should invoke `input-monitor.pause`.
    PauseReminders,
    /// Countdown elapsed to zero; host should invoke `input-monitor.rest-done`.
    Completed,
}

/// Mutable state for a dedicated CPUI break reminder window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestReminderState {
    pub remaining_seconds: i64,
    pub total_seconds: i64,
    pub manual: bool,
}

impl Default for RestReminderState {
    fn default() -> Self {
        Self {
            remaining_seconds: 300,
            total_seconds: 300,
            manual: false,
        }
    }
}

/// Recommended CPUI window options for displaying [`RestReminderWindow`] in a
/// separate fullscreen, undecorated, always-on-top window.
pub fn rest_window_options() -> Options {
    Options::new("休息提醒")
        .size(960, 600)
        .fullscreen(true)
        .always_on_top(true)
        .decorations(false)
        .skip_taskbar(true)
        .resizable(false)
}

/// Standalone `cpui::App` for a parent-managed break reminder window.
pub struct RestReminderWindow {
    state: RestReminderState,
    synced_at: Option<Instant>,
    last_action: RestReminderAction,
    dismissed: bool,
}

impl RestReminderWindow {
    pub fn new(state: RestReminderState) -> Self {
        Self {
            state,
            synced_at: Some(Instant::now()),
            last_action: RestReminderAction::None,
            dismissed: false,
        }
    }

    pub fn state(&self) -> &RestReminderState {
        &self.state
    }

    pub fn last_action(&self) -> RestReminderAction {
        self.last_action
    }

    pub fn is_dismissed(&self) -> bool {
        self.dismissed
    }

    /// Synchronizes countdown bounds from a `RestCountdownUpdated` or `RestReminderRequested` event.
    pub fn update_remaining(&mut self, remaining_seconds: i64, total_seconds: i64) {
        self.state.remaining_seconds = remaining_seconds.max(0);
        self.state.total_seconds = total_seconds.max(1);
        self.synced_at = Some(Instant::now());
    }

    /// Marks the window dismissed from an external `RestReminderDismissed` event.
    pub fn dismiss(&mut self) {
        self.dismissed = true;
    }

    /// Consumes and clears the latest terminal action reported by this window.
    pub fn take_action(&mut self) -> RestReminderAction {
        std::mem::replace(&mut self.last_action, RestReminderAction::None)
    }

    pub fn current_remaining_seconds(&self) -> i64 {
        let elapsed = self
            .synced_at
            .map_or(0, |started| started.elapsed().as_secs() as i64);
        (self.state.remaining_seconds - elapsed).max(0)
    }
}

impl App for RestReminderWindow {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if self.dismissed {
            ui.close_window();
            return;
        }
        let remaining = self.current_remaining_seconds();
        let action = render_rest_reminder(ui, remaining, self.state.total_seconds, self.state.manual);
        if action != RestReminderAction::None {
            self.last_action = action;
            self.dismissed = true;
            ui.close_window();
        }
    }
}

/// Renders the full-screen low-luminance break reminder overlay and returns any action triggered.
pub fn render_rest_reminder(
    ui: &mut Ui<'_>,
    remaining_seconds: i64,
    total_seconds: i64,
    manual: bool,
) -> RestReminderAction {
    let mut action = if ui.take_key(Key::Escape) {
        RestReminderAction::Skip
    } else {
        RestReminderAction::None
    };

    if remaining_seconds > 0 {
        ui.request_repaint_after(Duration::from_secs(1));
    }

    let bg = Color::hex(OVERLAY_BG).alpha(0.90);
    let icon_bg = Color::hex(OVERLAY_ICON_BG);
    let title_color = Color::hex(OVERLAY_TITLE);
    let time_color = Color::hex(OVERLAY_TIME);
    let subtitle_color = Color::hex(OVERLAY_SUBTITLE);
    let btn_fill = Color::hex(OVERLAY_BTN_FILL);
    let btn_border = Color::hex(OVERLAY_BTN_BORDER);
    let btn_text = Color::hex(OVERLAY_BTN_TEXT);

    let total = total_seconds.max(1) as f64;
    let clamped_rem = remaining_seconds.clamp(0, total_seconds.max(1)) as f64;
    let elapsed_fraction = ((total - clamped_rem) / total).clamp(0.0, 1.0);

    ui.overlay(Place::Fill)
        .fill()
        .center()
        .bg(bg)
        .p(24)
        .gap(16)
        .children(|ui| {
            ui.row()
                .size(68, 68)
                .center()
                .rounded_full()
                .bg(icon_bg)
                .children(|ui| {
                    ui.icon(IconName::Clock)
                        .size(30)
                        .text_color(Color::hex(OVERLAY_BG));
                });

            ui.text(if manual { "休息时间" } else { "该休息了" })
                .text_size(26)
                .font_semibold()
                .text_color(title_color);

            ui.text(format_mm_ss(remaining_seconds))
                .text_size(64)
                .font_light()
                .mono()
                .tabular_nums(true)
                .text_color(time_color);

            ui.progress(elapsed_fraction).w(240);

            ui.text("起身活动一下，看看远处")
                .text_size(14)
                .text_color(subtitle_color);

            ui.row().mt(18).gap(12).items_center().children(|ui| {
                let (_, skip_resp) = ui
                    .row()
                    .px(24)
                    .py(10)
                    .rounded_full()
                    .bg(btn_fill)
                    .border(1, btn_border)
                    .children_with_response(|ui| {
                        ui.text("跳过本次（Esc）")
                            .text_size(14)
                            .text_color(btn_text);
                    });
                if skip_resp.clicked() {
                    action = RestReminderAction::Skip;
                }

                let (_, pause_resp) = ui
                    .row()
                    .px(20)
                    .py(10)
                    .rounded_full()
                    .bg(Color::hex(OVERLAY_BG))
                    .border(1, btn_border)
                    .children_with_response(|ui| {
                        ui.text("暂停提醒")
                            .text_size(14)
                            .text_color(subtitle_color);
                    });
                if pause_resp.clicked() {
                    action = RestReminderAction::PauseReminders;
                }
            });
        });

    if action != RestReminderAction::None {
        action
    } else if remaining_seconds <= 0 {
        RestReminderAction::Completed
    } else {
        RestReminderAction::None
    }
}

/// Backward-compatible wrapper returning `true` when skipped or finished.
pub fn show_rest_overlay(ui: &mut Ui<'_>, remaining_seconds: i64) -> bool {
    matches!(
        render_rest_reminder(ui, remaining_seconds, remaining_seconds.max(1), false),
        RestReminderAction::Skip | RestReminderAction::Completed
    )
}
