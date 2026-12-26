//! Shared neutral-slate / cobalt palette and compact reusable UI helpers.

use cpui::{Color, IconName, Style, Theme, Tone, Ui};
use serde_json::{Value, json};

use crate::model::{
    BrokerAuditResult, ModuleHealth, Severity, classify_audit_result, classify_module_state,
    display_audit_result, display_state_text,
};

/// Derived colors honoring the parent theme's light or dark appearance with neutral slate
/// surfaces, cobalt accent, and restrained dividers.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub theme: Theme,
    pub accent: Color,
    pub divider: Color,
    pub row_alt: Color,
    pub row_selected: Color,
    pub row_hover: Color,
    pub panel_bg: Color,
    pub subtle_bg: Color,
    pub unread_bar: Color,
    pub warn_bar: Color,
    pub error_bar: Color,
}

impl Palette {
    pub fn from_theme(theme: Theme) -> Self {
        let dark = theme.is_dark();
        let accent = theme.accent;
        let divider = theme.border;
        let row_alt = theme.background.mix(theme.foreground, if dark { 0.03 } else { 0.018 });
        let row_selected = theme.background.mix(accent, if dark { 0.22 } else { 0.11 });
        let row_hover = theme.background.mix(theme.foreground, if dark { 0.06 } else { 0.04 });
        let panel_bg = theme.surface;
        let subtle_bg = theme.muted;
        let unread_bar = accent;
        let warn_bar = theme.warning;
        let error_bar = theme.danger;

        Self {
            theme,
            accent,
            divider,
            row_alt,
            row_selected,
            row_hover,
            panel_bg,
            subtle_bg,
            unread_bar,
            warn_bar,
            error_bar,
        }
    }

    pub fn severity_bar(self, severity: Severity) -> Option<Color> {
        match severity {
            Severity::Error => Some(self.error_bar),
            Severity::Warning => Some(self.warn_bar),
            _ => None,
        }
    }
}

pub fn severity_tone(severity: Severity) -> Tone {
    match severity {
        Severity::Debug => Tone::Neutral,
        Severity::Info => Tone::Accent,
        Severity::Warning => Tone::Warning,
        Severity::Error => Tone::Danger,
        Severity::Unknown => Tone::Neutral,
    }
}

pub fn severity_icon(severity: Severity) -> IconName {
    match severity {
        Severity::Debug => IconName::Terminal,
        Severity::Info => IconName::Info,
        Severity::Warning => IconName::Warning,
        Severity::Error => IconName::Error,
        Severity::Unknown => IconName::Info,
    }
}

pub fn module_state_tone(raw: &str) -> Tone {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" | "ready" | "ok" | "healthy" | "active" | "connected" | "registered"
        | "enabled" | "completed" | "succeeded" | "success" | "done" => Tone::Success,
        "starting" | "restarting" | "stopping" | "pending" => Tone::Accent,
        "warning" | "warn" | "degraded" => Tone::Warning,
        "error" | "err" | "fault" | "faulted" | "failed" | "fail" | "crash" | "crashed"
        | "unhealthy" | "disconnected" | "timeout" => Tone::Danger,
        _ => match classify_module_state(raw) {
            ModuleHealth::Healthy => Tone::Success,
            ModuleHealth::Abnormal => Tone::Danger,
            ModuleHealth::Stopped => Tone::Neutral,
        },
    }
}

pub fn render_severity_badge(ui: &mut Ui<'_>, severity: Severity, show_icon: bool) {
    let mut badge = ui.badge(severity.label_zh()).tone(severity_tone(severity));
    if show_icon {
        badge = badge.icon(severity_icon(severity));
    }
    drop(badge);
}

pub fn render_state_badge(ui: &mut Ui<'_>, raw_state: &str) {
    let text = display_state_text(raw_state);
    ui.badge(text).tone(module_state_tone(raw_state));
}

pub fn audit_result_tone(kind: BrokerAuditResult) -> Tone {
    match kind {
        BrokerAuditResult::Allowed => Tone::Success,
        BrokerAuditResult::Denied => Tone::Warning,
        BrokerAuditResult::Error => Tone::Danger,
        BrokerAuditResult::Other => Tone::Neutral,
    }
}

pub fn render_audit_result_badge(ui: &mut Ui<'_>, raw_result: &str) {
    let kind = classify_audit_result(raw_result);
    ui.badge(display_audit_result(raw_result))
        .tone(audit_result_tone(kind));
}

/// Renders a warning notice for bounded/evicted history counters.
pub fn render_dropped_notice(ui: &mut Ui<'_>, text: &str) {
    ui.alert(text).warning();
}

/// Renders a recovery empty state when data is empty because the latest refresh failed.
pub fn render_error_empty(
    ui: &mut Ui<'_>,
    title: &str,
    error: &str,
    busy: bool,
    cmd: &mut Option<(String, Value)>,
) {
    let description = if error.trim().is_empty() {
        "暂时无法获取最新数据，请检查后台服务连接后重试。".to_owned()
    } else {
        format!("暂时无法获取最新数据：{error}，请检查后台服务连接后重试。")
    };
    ui.empty(title)
        .icon(IconName::Warning)
        .description(description)
        .children(|ui| {
            if ui
                .button("重新加载")
                .icon(IconName::Refresh)
                .primary()
                .small()
                .loading(busy)
                .clicked()
            {
                emit_refresh(cmd);
            }
        });
}

/// Renders a subtle note when cached records remain visible during a refresh failure.
pub fn render_stale_cache_note(ui: &mut Ui<'_>, palette: Palette, message: &str) {
    ui.row()
        .w_fill()
        .gap(6)
        .items_center()
        .children(|ui| {
            ui.icon(IconName::Warning)
                .size(14)
                .text_color(palette.theme.warning);
            ui.text(message).text_sm().muted().w_fill().truncate();
        });
}

/// Renders a compact horizontal chip bar for module filters when there are distinct modules.
pub fn render_module_chips(
    ui: &mut Ui<'_>,
    label: &str,
    modules: &[(String, usize)],
    selected: &mut String,
) {
    if modules.is_empty() {
        return;
    }
    ui.flow().w_fill().gap(4).items_center().children(|ui| {
        ui.text(label).text_sm().muted();
        let all_active = selected.is_empty();
        let all_btn = ui
            .button("全部")
            .small()
            .when(all_active, |b| b.primary())
            .when(!all_active, |b| b.ghost());
        if all_btn.clicked() {
            selected.clear();
        }
        for (module_id, count) in modules {
            let active = selected.eq_ignore_ascii_case(module_id);
            ui.key(module_id.as_str(), |ui| {
                let text = format!("{module_id} ({count})");
                let btn = ui
                    .button(text)
                    .small()
                    .when(active, |b| b.primary())
                    .when(!active, |b| b.outline());
                if btn.clicked() {
                    if active {
                        selected.clear();
                    } else {
                        selected.clone_from(module_id);
                    }
                }
            });
        }
    });
}

/// Renders a restrained 1px horizontal divider without adding outer box chrome.
pub fn thin_rule(ui: &mut Ui<'_>, palette: Palette) {
    ui.container(Style::default().w_fill().h(1).bg(palette.divider));
}

/// Renders a vertical accent strip inside a list row.
pub fn row_accent_strip(ui: &mut Ui<'_>, color: Option<Color>) {
    let fill = color.unwrap_or(Color::hex(0).alpha(0.0));
    ui.container(Style::default().w(3).h_fill().bg(fill));
}

/// Records only the first emitted command in the current frame.
pub fn emit_cmd(slot: &mut Option<(String, Value)>, name: &str, args: Value) {
    if slot.is_none() {
        *slot = Some((name.to_owned(), args));
    }
}

pub fn emit_refresh(slot: &mut Option<(String, Value)>) {
    emit_cmd(slot, "refresh", json!({}));
}

pub fn emit_navigate(slot: &mut Option<(String, Value)>, id: &str) {
    emit_cmd(slot, "navigate", json!({ "id": id }));
}

pub fn emit_module_restart(slot: &mut Option<(String, Value)>, id: &str) {
    emit_cmd(slot, "module.restart", json!({ "id": id }));
}

/// Copies `text` to the host clipboard and records an inline confirmation status message.
pub fn copy_with_status(ui: &mut Ui<'_>, status: &mut String, label: &str, text: String) {
    ui.copy_text(text);
    *status = format!("已复制{label}");
}

/// Wide split threshold in logical pixels for master-detail layout.
pub fn is_wide_layout(ui: &mut Ui<'_>) -> bool {
    ui.available_width() >= 760.0
}

/// Computes a consistent list height hint on narrow stacked layouts.
pub fn stacked_detail_height(ui: &Ui<'_>) -> f32 {
    let (_, h) = ui.window_size();
    (h * 0.36).clamp(160.0, 260.0)
}

/// Renders a subtle action-status banner when non-empty, with a dismiss control.
pub fn render_status_strip(ui: &mut Ui<'_>, palette: Palette, status: &mut String) {
    if status.is_empty() {
        return;
    }
    let text = status.clone();
    let clear = ui
        .row()
        .w_fill()
        .px(10)
        .py(4)
        .gap(8)
        .bg(palette.subtle_bg)
        .rounded_sm()
        .items_center()
        .children(|ui| {
            ui.icon(IconName::ClipboardCheck)
                .size(14)
                .text_color(palette.accent);
            ui.text(text).text_sm().w_fill().truncate();
            ui.button("关闭提示")
                .icon(IconName::Close)
                .ghost()
                .small()
                .icon_only()
                .tooltip("关闭提示")
                .clicked()
        });
    if clear {
        status.clear();
    }
}
