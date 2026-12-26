use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, IconName, Key, Rect, Response, Sizing, Style, Tone, Ui, Widget};

use crate::theme::WorkspacePalette;

/// Returns `(foreground_or_dot, soft_background)` for a semantic tone in the active palette.
pub(crate) fn tone_colors(palette: &WorkspacePalette, tone: Tone) -> (Color, Color) {
    let t = &palette.theme;
    match tone {
        Tone::Accent => (palette.cobalt_ink, palette.cobalt_soft),
        Tone::Success => (t.success, palette.success_soft),
        Tone::Warning => (t.warning, palette.warning_soft),
        Tone::Danger => (t.danger, palette.danger_soft),
        Tone::Neutral => (t.muted_foreground, t.muted),
    }
}

/// Crisp geometric brand mark (cobalt tile with subtle 2x2 modular grid).
pub(crate) fn brand_mark(ui: &mut Ui<'_>, palette: &WorkspacePalette, size: f32) {
    let accent = palette.theme.accent;
    let accent_top = Color::hex(0x3b82f6);
    let tile_hi = Color::hex(0xffffff).alpha(0.95);
    let tile_lo = Color::hex(0xffffff).alpha(0.62);

    ui.canvas(size, size).pointer_events_none().paint(move |p| {
        let (w, h) = p.size();
        let radius = (w * 0.25).max(4.0);
        p.rounded(Rect::new(0.0, 0.0, w, h), radius, accent);
        // Subtle inner highlight along the top half for native crispness.
        p.rounded(
            Rect::new(1.0, 1.0, (w - 2.0).max(0.0), ((h - 2.0) * 0.42).max(0.0)),
            (radius - 1.0).max(2.0),
            accent_top.alpha(0.32),
        );
        let pad = w * 0.24;
        let gap = w * 0.09;
        let cell = ((w - pad * 2.0 - gap) / 2.0).max(2.0);
        let r = (cell * 0.24).max(1.0);
        p.rounded(Rect::new(pad, pad, cell, cell), r, tile_hi);
        p.rounded(Rect::new(pad + cell + gap, pad, cell, cell), r, tile_lo);
        p.rounded(Rect::new(pad, pad + cell + gap, cell, cell), r, tile_lo);
        p.rounded(
            Rect::new(pad + cell + gap, pad + cell + gap, cell, cell),
            r,
            tile_hi,
        );
    });
}

/// Filled circular indicator dot drawn cleanly at any DPI.
pub(crate) fn status_dot(ui: &mut Ui<'_>, color: Color, size: f32) {
    ui.canvas(size, size).pointer_events_none().paint(move |p| {
        let (w, h) = p.size();
        let d = w.min(h);
        p.rounded(Rect::new(0.0, 0.0, d, d), d / 2.0, color);
    });
}

/// Accessible foreground ink for text rendered on top of a soft tone background.
pub(crate) fn tone_text_color(palette: &WorkspacePalette, tone: Tone) -> Color {
    let (dot, _) = tone_colors(palette, tone);
    if palette.is_dark {
        match tone {
            Tone::Neutral => palette.theme.muted_foreground,
            _ => dot,
        }
    } else {
        match tone {
            Tone::Accent => palette.cobalt_ink,
            Tone::Success => Color::hex(0x15803d),
            Tone::Warning => Color::hex(0xb45309),
            Tone::Danger => Color::hex(0xb91c1c),
            Tone::Neutral => palette.theme.muted_foreground,
        }
    }
}

/// Quiet bordered status pill with a semantic dot and readable text.
pub(crate) fn status_pill(ui: &mut Ui<'_>, palette: &WorkspacePalette, label: &str, tone: Tone) {
    let (dot, bg) = tone_colors(palette, tone);
    let text_color = tone_text_color(palette, tone);
    ui.row()
        .px(7)
        .py(2)
        .gap(5)
        .bg(bg)
        .border(1, dot.alpha(if palette.is_dark { 0.22 } else { 0.18 }))
        .rounded_full()
        .items_center()
        .children(|ui| {
            status_dot(ui, dot, 6.0);
            ui.text(label)
                .text_sm()
                .font_medium()
                .text_color(text_color)
                .truncate();
        });
}

/// Small muted numeric count pill used in section headers.
pub(crate) fn count_pill(ui: &mut Ui<'_>, palette: &WorkspacePalette, text: &str, tone: Tone) {
    let (fg, bg) = tone_colors(palette, tone);
    let text_color = match tone {
        Tone::Neutral => palette.theme.muted_foreground,
        _ => fg,
    };
    let min_h = (17.0_f32).max(palette.theme.font_size_sm + 5.0);
    ui.row()
        .min_w(18)
        .min_h(min_h)
        .px(5)
        .bg(bg)
        .rounded_full()
        .center()
        .children(|ui| {
            ui.text(text)
                .text_size(11)
                .font_medium()
                .tabular_nums(true)
                .text_color(text_color)
                .truncate();
        });
}

/// Rounded slate icon tile for tools, growing gently when text scale increases.
pub(crate) fn tool_icon_tile(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    icon: IconName,
    base_size: f32,
    highlighted: bool,
) {
    let t = &palette.theme;
    let size = base_size.max(t.font_size + 16.0);
    let bg = if highlighted {
        palette.cobalt_soft
    } else {
        t.muted
    };
    let border = if highlighted {
        palette.cobalt_ink.alpha(0.28)
    } else {
        t.border
    };
    let fg = if highlighted {
        palette.cobalt_ink
    } else {
        t.muted_foreground
    };
    let icon_size = (size * 0.54).round();
    ui.row()
        .size(size, size)
        .bg(bg)
        .border(1, border)
        .rounded(t.radius)
        .center()
        .children(|ui| {
            ui.icon(icon).size(icon_size).text_color(fg);
        });
}

/// Static 5px rounded progress bar exposed as an accessible meter (no idle repaint loop).
pub(crate) fn progress_bar(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    fraction: f64,
    tone: Tone,
    aria_label: &str,
) {
    let clamped = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let clamped_f32 = clamped as f32;
    let track = palette.theme.muted;
    let fill_color = match tone {
        Tone::Accent => palette.theme.accent,
        Tone::Success => palette.theme.success,
        Tone::Warning => palette.theme.warning,
        Tone::Danger => palette.theme.danger,
        Tone::Neutral => palette.theme.muted_foreground.alpha(0.65),
    };
    ui.canvas(Sizing::FILL, 5)
        .pointer_events_none()
        .aria_role(Role::Meter)
        .aria_label(aria_label)
        .aria_range(clamped, 0.0, 1.0)
        .paint(move |p| {
            let (w, h) = p.size();
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            p.rounded(Rect::new(0.0, 0.0, w, h), h / 2.0, track);
            if clamped_f32 > 0.0 {
                let fill_w = (w * clamped_f32).max(h).min(w);
                p.rounded(Rect::new(0.0, 0.0, fill_w, h), h / 2.0, fill_color);
            }
        });
}

/// Standard crisp flat desktop panel card with 1px hairline border.
pub(crate) fn panel_card<R>(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    f: impl FnOnce(&mut Ui<'_>) -> R,
) -> R {
    let t = &palette.theme;
    // Do not set overflow_hidden on a fit-height column: CPUI collapses clipping fit axes to 0.
    let mut container = ui
        .column()
        .w_fill()
        .bg(t.surface)
        .border(1, t.border)
        .rounded(t.radius_lg);
    if !palette.is_dark {
        container = container.shadow(6, 1, t.shadow);
    }
    container.children(f)
}

/// Section header with icon, title, optional count badge, and optional trailing link action.
/// Returns `true` when the trailing action link is clicked or activated by keyboard.
pub(crate) fn section_header(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    icon: IconName,
    title: &str,
    count: Option<(usize, Tone)>,
    action_label: Option<&str>,
) -> bool {
    let t = &palette.theme;
    let mut clicked = false;
    ui.row()
        .w_fill()
        .min_h(26)
        .gap(6)
        .items_center()
        .children(|ui| {
            ui.icon(icon).size(14).text_color(t.muted_foreground);
            ui.text(title)
                .text_size(13)
                .font_semibold()
                .text_color(t.foreground)
                .truncate();
            if let Some((n, tone)) = count
                && n > 0
            {
                let text = n.to_string();
                count_pill(ui, palette, &text, tone);
            }
            ui.spacer();
            if let Some(label) = action_label
                && ui.button(label).link().small().clicked()
            {
                clicked = true;
            }
        });
    clicked
}

/// Semantic landmark wrapper (e.g., `Role::Navigation`) for assistive technology.
struct Landmark<F> {
    style: Style,
    build: F,
}

impl<F: FnOnce(&mut Ui<'_>)> Widget for Landmark<F> {
    fn show(self, ui: &mut Ui<'_>) -> Response {
        let (_, response) = ui.container(self.style).children_with_response(self.build);
        response
    }
}

pub(crate) fn landmark(
    ui: &mut Ui<'_>,
    role: Role,
    aria_label: &str,
    style: Style,
    build: impl FnOnce(&mut Ui<'_>),
) {
    ui.add(Landmark { style, build })
        .aria_role(role)
        .aria_label(aria_label);
}

/// Keyboard- and AccessKit-focusable clickable row, tile, or pill.
///
/// Uses a stacked interactive canvas layer so `Tab` / `Shift+Tab`, focus rings, `Enter` / `Space`
/// activation, pointer clicks, and AccessKit `Action::Click` / `Action::Focus` all share one
/// focus stop covering the full visual surface.
pub(crate) struct FocusSurface<F> {
    /// Outer stack style (sizing, min/max, background, border, radius, shadow; no padding).
    pub(crate) outer: Style,
    /// Inner content layout style (direction, alignment, gap, padding; no bg/border/radius).
    pub(crate) inner: Style,
    pub(crate) hover_bg: Color,
    pub(crate) active_bg: Color,
    pub(crate) hover_border: Option<Color>,
    pub(crate) disabled: bool,
    pub(crate) radius: f32,
    pub(crate) build: F,
}

pub(crate) fn focus_surface<F: FnOnce(&mut Ui<'_>)>(
    ui: &mut Ui<'_>,
    role: Role,
    aria_label: &str,
    aria_description: Option<&str>,
    tooltip: Option<&str>,
    surface: FocusSurface<F>,
) -> bool {
    let FocusSurface {
        outer,
        inner,
        hover_bg,
        active_bg,
        hover_border,
        disabled,
        radius,
        build,
    } = surface;

    let mut outer_style = outer;
    if disabled {
        outer_style = outer_style.dimmed(&ui.theme(), true);
    }

    ui.container(outer_style)
        .disabled(disabled)
        .hover(|s| {
            let s = s.bg(hover_bg);
            if let Some(color) = hover_border {
                s.border(1, color)
            } else {
                s
            }
        })
        .active(|s| s.bg(active_bg))
        .children(|ui| {
            ui.container(inner).children(build);
            let mut canvas = ui
                .canvas(Sizing::FILL, Sizing::FILL)
                .keys(&[Key::Enter, Key::Space])
                .rounded(radius)
                .aria_role(role)
                .aria_label(aria_label);
            if let Some(desc) = aria_description
                && !desc.is_empty()
            {
                canvas = canvas.aria_description(desc);
            }
            let resp = canvas.paint(|_| {});
            if !disabled {
                if resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                if let Some(tip) = tooltip
                    && !tip.is_empty()
                {
                    ui.tooltip(&resp, tip);
                }
            }
            !disabled
                && (resp.clicked()
                    || ui.key_pressed_on(&resp, Key::Enter)
                    || ui.key_pressed_on(&resp, Key::Space))
        })
}

/// Native accessible favorite star toggle (`Role::Button` with `Toggled::True/False`).
pub(crate) fn star_toggle(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    tool_title: &str,
    favorite: bool,
) -> bool {
    let tip = if favorite { "取消收藏" } else { "收藏" };
    let aria = if favorite {
        format!("取消收藏 {tool_title}")
    } else {
        format!("收藏 {tool_title}")
    };
    let mut state = favorite;
    ui.with_theme(palette.star_theme(favorite), |ui| {
        ui.toggle(&mut state, &aria)
            .icon(IconName::Star)
            .icon_only()
            .small()
            .tooltip(tip)
            .changed()
    })
}

/// Native accessible quick-action pin toggle (`Role::Button` with `Toggled::True/False`).
pub(crate) fn pin_toggle(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    tool_title: &str,
    pinned: bool,
) -> bool {
    let tip = if pinned {
        "取消固定到工作台"
    } else {
        "固定到工作台"
    };
    let aria = if pinned {
        format!("取消固定 {tool_title} 到工作台")
    } else {
        format!("固定 {tool_title} 到工作台")
    };
    let mut state = pinned;
    ui.with_theme(palette.pin_theme(pinned), |ui| {
        ui.toggle(&mut state, &aria)
            .icon(IconName::Pin)
            .icon_only()
            .small()
            .tooltip(tip)
            .changed()
    })
}
