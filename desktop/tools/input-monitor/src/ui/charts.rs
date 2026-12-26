//! Custom CPUI Canvas charts, heatmaps, ratio bars, and category strips.

use cpui::{
    Color, ColorStop, FillRule, Font, GradientShape, LineCap, Path, Rect, Sizing, StrokeStyle, Ui,
};

use super::calendar::CivilDate;
use super::format::{format_compact_duration, format_duration};
use super::palette::{ACCENT_BLUE, ACCENT_INDIGO, category_color, heat_color};

#[derive(Debug, Clone)]
pub struct TrackScreenView {
    pub name: String,
    pub sample_count: i64,
    pub counts: Vec<i32>,
    pub cols: usize,
    pub rows: usize,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone)]
pub struct CategorySlice {
    pub label: String,
    pub seconds: f64,
}

pub fn ratio_bar(ui: &mut Ui<'_>, ratio: f64, fill: Color) {
    let clamped = ratio.clamp(0.0, 1.0) as f32;
    ui.canvas(Sizing::FILL, 10).paint(|p| {
        let (w, h) = p.size();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        p.rounded(Rect::new(0.0, 0.0, w, h), 3.0, p.theme().muted);
        if clamped > 0.0 {
            let bw = (w * clamped).max(2.0);
            p.rounded(Rect::new(0.0, 0.0, bw, h), 3.0, fill);
        }
    });
}

pub fn category_strip(ui: &mut Ui<'_>, slices: &[CategorySlice]) {
    let total: f64 = slices.iter().map(|s| s.seconds.max(0.0)).sum();
    ui.canvas(Sizing::FILL, 14).paint(|p| {
        let (w, h) = p.size();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        if slices.is_empty() || total <= 0.0 {
            p.rounded(Rect::new(0.0, 0.0, w, h), 3.0, p.theme().muted);
            return;
        }
        let mut x = 0.0_f32;
        for slice in slices {
            let sw = (w as f64 * (slice.seconds.max(0.0) / total)) as f32;
            if sw > 0.0 {
                p.rounded(
                    Rect::new(x, 0.0, sw.max(1.0), h),
                    2.0,
                    category_color(&slice.label),
                );
                x += sw;
            }
        }
    });
}

pub fn activity_bar_chart(
    ui: &mut Ui<'_>,
    values: &[f64],
    labels: &[String],
    use_hours: bool,
) {
    let max_val = values.iter().copied().fold(0.0_f64, f64::max);
    let has_data = !values.is_empty() && max_val > 0.0;
    let pointer = ui.pointer();
    let count = values.len();

    let resp = ui.canvas(Sizing::FILL, 140).track_pointer().paint(|p| {
        let (w, h) = p.size();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let muted = p.theme().muted_foreground;
        if !has_data {
            p.text(Font::ui(12.0), (12.0, h * 0.45), "暂无数据", muted);
            return;
        }
        let plot_x = 8.0_f32;
        let plot_y = 10.0_f32;
        let plot_w = (w - 16.0).max(8.0);
        let plot_h = (h - 32.0).max(8.0);
        let plot_bottom = plot_y + plot_h;
        let gap = if count > 40 { 1.0_f32 } else { 3.0_f32 };
        let bar_w = ((plot_w - gap * (count.saturating_sub(1) as f32)) / count.max(1) as f32)
            .max(2.0);
        let hover_idx = pointer.and_then(|(px, py)| {
            let r = p.response().rect();
            if !p.response().hovered() || r.w <= 0.0 {
                return None;
            }
            let lx = px - r.x;
            let ly = py - r.y;
            if ly < 0.0 || ly > h {
                return None;
            }
            let idx = ((lx - plot_x) / plot_w * count as f32).floor() as isize;
            if idx >= 0 && (idx as usize) < count {
                Some(idx as usize)
            } else {
                None
            }
        });

        let bar_idle = Color::hex(ACCENT_BLUE).alpha(0.75);
        let bar_hover = Color::hex(ACCENT_BLUE);
        for (idx, &val) in values.iter().enumerate() {
            let bh = ((val / max_val) as f32 * plot_h).max(if val > 0.0 { 1.5 } else { 0.0 });
            let x = plot_x + idx as f32 * (bar_w + gap);
            if bh > 0.0 {
                let color = if hover_idx == Some(idx) {
                    bar_hover
                } else {
                    bar_idle
                };
                p.rounded(Rect::new(x, plot_bottom - bh, bar_w, bh), 3.0, color);
            }
        }

        let stride = (count / 8).max(1);
        for idx in (0..count).step_by(stride) {
            let label = labels.get(idx).map(String::as_str).unwrap_or("");
            let short = if !label.is_empty() {
                short_day_label(label)
            } else if use_hours {
                format!("{idx}")
            } else {
                format!("{idx}:00")
            };
            let lx = plot_x + idx as f32 * plot_w / count.max(1) as f32;
            p.text(Font::ui(10.0), (lx, plot_bottom + 4.0), short, muted);
        }
    });

    if has_data
        && resp.hovered()
        && let Some((px, _)) = pointer
    {
        let r = resp.rect();
        if r.w > 16.0 {
            let plot_w = r.w - 16.0;
            let idx = ((px - r.x - 8.0) / plot_w * count as f32).floor() as isize;
            if idx >= 0 && (idx as usize) < count {
                let i = idx as usize;
                let title = labels
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| format!("{i}:00"));
                ui.tooltip(&resp, format_args!("{title} · {}", format_duration(values[i])));
            }
        }
    }
}

pub fn frequency_chart(
    ui: &mut Ui<'_>,
    values: &[f64],
    labels: &[String],
    unit_text: &str,
) {
    let max_val = values.iter().copied().fold(0.0_f64, f64::max);
    let has_data = !values.is_empty() && max_val > 0.0;
    let pointer = ui.pointer();
    let count = values.len();

    let resp = ui.canvas(Sizing::FILL, 150).track_pointer().paint(|p| {
        let (w, h) = p.size();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let muted = p.theme().muted_foreground;
        if !has_data {
            p.text(Font::ui(12.0), (12.0, h * 0.45), "暂无数据", muted);
            return;
        }
        let plot_x = 8.0_f32;
        let plot_y = 10.0_f32;
        let plot_w = (w - 16.0).max(8.0);
        let plot_h = (h - 32.0).max(8.0);
        let plot_bottom = plot_y + plot_h;
        let point_at = |idx: usize, val: f64| -> (f32, f32) {
            let x = if count <= 1 {
                plot_x
            } else {
                plot_x + (idx as f32 / (count - 1) as f32) * plot_w
            };
            let y = plot_bottom - (val / max_val) as f32 * plot_h;
            (x, y)
        };

        let mut area = Path::new();
        area.move_to(plot_x, plot_bottom);
        for (idx, &val) in values.iter().enumerate() {
            let (x, y) = point_at(idx, val);
            if idx == 0 {
                area.line_to(x, plot_bottom);
            }
            area.line_to(x, y);
        }
        area.line_to(plot_x + plot_w, plot_bottom);
        area.close();
        let stops = [
            ColorStop::new(Color::hex(ACCENT_BLUE).alpha(0.35), 0.0),
            ColorStop::new(Color::hex(ACCENT_INDIGO).alpha(0.05), 1.0),
        ];
        p.fill_path_gradient(
            &area,
            FillRule::NonZero,
            GradientShape::Linear(180.0),
            &stops,
            Rect::new(plot_x, plot_y, plot_w, plot_h),
        );

        let mut line = Path::new();
        for (idx, &val) in values.iter().enumerate() {
            let (x, y) = point_at(idx, val);
            if idx == 0 {
                line.move_to(x, y);
            } else {
                line.line_to(x, y);
            }
        }
        p.stroke_path(
            &line,
            StrokeStyle::new(1.6).cap(LineCap::Round),
            Color::hex(ACCENT_BLUE),
        );

        let mut ticks = [0, count / 4, count / 2, count * 3 / 4, count.saturating_sub(1)];
        ticks.sort_unstable();
        let mut prev = usize::MAX;
        for tick in ticks {
            if tick == prev || tick >= count {
                continue;
            }
            prev = tick;
            let (tx, _) = point_at(tick, 0.0);
            let lbl = freq_label(labels, tick);
            p.text(
                Font::ui(10.0),
                ((tx - 12.0).max(plot_x), plot_bottom + 4.0),
                lbl,
                muted,
            );
        }

        if p.response().hovered()
            && let Some((px, _)) = pointer
        {
            let r = p.response().rect();
            if r.w > 16.0 && count > 1 {
                let t = ((px - r.x - plot_x) / plot_w).clamp(0.0, 1.0);
                let idx = (t * (count - 1) as f32).round() as usize;
                let (hx, hy) = point_at(idx, values[idx]);
                p.line((hx, plot_y), (hx, plot_bottom), 1.0, muted.alpha(0.6));
                p.rounded(Rect::new(hx - 3.5, hy - 3.5, 7.0, 7.0), 3.5, Color::hex(ACCENT_BLUE));
            }
        }
    });

    if has_data
        && resp.hovered()
        && let Some((px, _)) = pointer
    {
        let r = resp.rect();
        if r.w > 16.0 && count > 0 {
            let t = ((px - r.x - 8.0) / (r.w - 16.0)).clamp(0.0, 1.0);
            let idx = (t * count.saturating_sub(1) as f32).round() as usize;
            let lbl = freq_label(labels, idx);
            ui.tooltip(&resp, format_args!("{lbl} · {:.0} {unit_text}", values[idx]));
        }
    }
}

fn freq_label(labels: &[String], idx: usize) -> String {
    if let Some(lbl) = labels.get(idx)
        && !lbl.trim().is_empty()
    {
        return short_day_label(lbl);
    }
    let minute = idx * 10;
    format!("{:02}:00", minute / 60)
}

fn short_day_label(label: &str) -> String {
    if label.len() > 5 {
        label[label.len() - 5..].to_string()
    } else {
        label.to_string()
    }
}

pub fn hourly_heatmap(
    ui: &mut Ui<'_>,
    day_labels: &[String],
    values: &[f64],
    duration_kind: bool,
) {
    let rows = day_labels.len();
    let max_val = values.iter().copied().fold(0.0_f64, f64::max).max(1.0);
    let label_w = 44.0_f32;
    let gap = 2.0_f32;
    let cell_h = 20.0_f32;
    let header_h = 16.0_f32;
    let height = header_h + (rows.max(1) as f32) * (cell_h + gap) + 4.0;
    let pointer = ui.pointer();

    let resp = ui.canvas(Sizing::FILL, height).track_pointer().paint(|p| {
        let (w, h) = p.size();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let dark = p.theme().is_dark();
        let muted = p.theme().muted_foreground;
        if rows == 0 {
            p.text(Font::ui(12.0), (12.0, h * 0.45), "暂无热力数据", muted);
            return;
        }
        let grid_w = (w - label_w).max(24.0);
        let cell_w = ((grid_w - gap * 23.0) / 24.0).max(5.0);
        for hour in (0..24).step_by(3) {
            let x = label_w + hour as f32 * (cell_w + gap);
            p.text(Font::ui(9.0), (x, 1.0), format!("{hour}"), muted);
        }
        for (row, day) in day_labels.iter().enumerate() {
            let y = header_h + row as f32 * (cell_h + gap);
            p.text(Font::ui(10.0), (0.0, y + 3.0), day, muted);
            for hour in 0..24 {
                let idx = row * 24 + hour;
                let val = values.get(idx).copied().unwrap_or(0.0);
                let x = label_w + hour as f32 * (cell_w + gap);
                p.rounded(
                    Rect::new(x, y, cell_w, cell_h),
                    3.0,
                    heat_color(val, max_val, dark),
                );
            }
        }
    });

    if rows > 0
        && resp.hovered()
        && let Some((px, py)) = pointer
    {
        let r = resp.rect();
        if r.w > label_w + 10.0 {
            let grid_w = r.w - label_w;
            let cell_w = ((grid_w - gap * 23.0) / 24.0).max(5.0);
            let row = ((py - r.y - header_h) / (cell_h + gap)).floor() as isize;
            let hour = ((px - r.x - label_w) / (cell_w + gap)).floor() as isize;
            if row >= 0 && (row as usize) < rows && (0..24).contains(&hour) {
                let val = values
                    .get((row as usize) * 24 + hour as usize)
                    .copied()
                    .unwrap_or(0.0);
                let val_str = if duration_kind {
                    format_compact_duration(val)
                } else {
                    format!("{val:.0} 次")
                };
                ui.tooltip(
                    &resp,
                    format_args!("{} {hour}:00 · {val_str}", day_labels[row as usize]),
                );
            }
        }
    }
}

pub fn week_grid_heatmap(
    ui: &mut Ui<'_>,
    values: &[f64],
    aligned_start: &str,
    duration_kind: bool,
) {
    let max_val = values.iter().copied().fold(0.0_f64, f64::max).max(1.0);
    let gap = 3.0_f32;
    let label_w = 18.0_f32;
    let top_pad = 8.0_f32;
    let weeks = ((values.len().max(1) as f32) / 7.0).ceil() as usize;
    let pointer = ui.pointer();
    let start_date = CivilDate::parse(aligned_start);

    let resp = ui.canvas(Sizing::FILL, 130).track_pointer().paint(|p| {
        let (w, h) = p.size();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let dark = p.theme().is_dark();
        let muted = p.theme().muted_foreground;
        let available = (w - label_w).max(40.0);
        let cell = ((available - gap * (weeks.saturating_sub(1) as f32)) / weeks.max(1) as f32)
            .floor()
            .clamp(6.0, 13.0);
        let weekdays = ["一", "", "三", "", "五", "", "日"];
        for (wd, lbl) in weekdays.iter().enumerate() {
            if !lbl.is_empty() {
                p.text(
                    Font::ui(9.0),
                    (0.0, top_pad + wd as f32 * (cell + gap)),
                    *lbl,
                    muted,
                );
            }
        }
        for week in 0..weeks {
            for wd in 0..7 {
                let idx = week * 7 + wd;
                if idx >= values.len() {
                    continue;
                }
                let x = label_w + week as f32 * (cell + gap);
                let y = top_pad + wd as f32 * (cell + gap);
                p.rounded(
                    Rect::new(x, y, cell, cell),
                    2.5,
                    heat_color(values[idx], max_val, dark),
                );
            }
        }
    });

    if !values.is_empty()
        && resp.hovered()
        && let Some((px, py)) = pointer
    {
        let r = resp.rect();
        if r.w > label_w + 10.0 {
            let available = r.w - label_w;
            let cell = ((available - gap * (weeks.saturating_sub(1) as f32)) / weeks.max(1) as f32)
                .floor()
                .clamp(6.0, 13.0);
            let week = ((px - r.x - label_w) / (cell + gap)).floor() as isize;
            let wd = ((py - r.y - top_pad) / (cell + gap)).floor() as isize;
            if week >= 0 && (0..7).contains(&wd) {
                let idx = (week as usize) * 7 + wd as usize;
                if idx < values.len() {
                    let day_lbl = start_date
                        .map(|d| d.add_days(idx as i64).format())
                        .unwrap_or_else(|| format!("第 {} 天", idx + 1));
                    let val_str = if duration_kind {
                        format_compact_duration(values[idx])
                    } else {
                        format!("{:.0} 次", values[idx])
                    };
                    ui.tooltip(&resp, format_args!("{day_lbl} · {val_str}"));
                }
            }
        }
    }
}

pub fn track_heatmap(ui: &mut Ui<'_>, screen: &TrackScreenView) {
    let pw = screen.width.max(1) as f32;
    let ph = screen.height.max(1) as f32;
    let max_w = 340.0_f32;
    let max_h = 200.0_f32;
    let scale = (max_w / pw).min(max_h / ph);
    let draw_w = (pw * scale).round().max(110.0);
    let draw_h = (ph * scale).round().max(80.0);
    let cols = screen.cols.max(1);
    let rows = screen.rows.max(1);
    let max_count = screen.counts.iter().copied().max().unwrap_or(0);
    let pointer = ui.pointer();

    let resp = ui
        .canvas(draw_w, draw_h)
        .rounded(8)
        .track_pointer()
        .paint(|p| {
            let (w, h) = p.size();
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            p.rounded(Rect::new(0.0, 0.0, w, h), 8.0, p.theme().muted);
            if max_count <= 0 {
                p.text(
                    Font::ui(12.0),
                    (12.0, h * 0.45),
                    "暂无轨迹数据",
                    p.theme().muted_foreground,
                );
                return;
            }
            let cw = w / cols as f32;
            let ch = h / rows as f32;
            for row in 0..rows {
                for col in 0..cols {
                    let count = screen.counts.get(row * cols + col).copied().unwrap_or(0);
                    if count <= 0 {
                        continue;
                    }
                    let t = (count as f32 / max_count as f32).clamp(0.0, 1.0);
                    p.rounded(
                        Rect::new(col as f32 * cw, row as f32 * ch, cw, ch),
                        2.0,
                        Color::hex(ACCENT_INDIGO).alpha(0.14 + 0.76 * t),
                    );
                }
            }
        });

    if max_count > 0
        && resp.hovered()
        && let Some((px, py)) = pointer
    {
        let r = resp.rect();
        if r.w > 0.0 && r.h > 0.0 {
            let col = ((px - r.x) / r.w * cols as f32).floor() as isize;
            let row = ((py - r.y) / r.h * rows as f32).floor() as isize;
            if col >= 0 && (col as usize) < cols && row >= 0 && (row as usize) < rows {
                let count = screen
                    .counts
                    .get((row as usize) * cols + col as usize)
                    .copied()
                    .unwrap_or(0);
                if count > 0 {
                    ui.tooltip(&resp, format_args!("经过 {count} 次"));
                }
            }
        }
    }
}
