//! Native CPUI `ui.canvas` telemetry chart for temperature, dew point, thresholds,
//! and cooling relay state. Strictly driven by real collected samples (no fake data).

use cpui::{Color, FillRule, Font, Path, Rect, Sizing, StrokeStyle, Ui};

use crate::common::cooling_label;
use super::state::{PageState, SamplePoint, short_timestamp};

pub fn draw_temperature_chart(ui: &mut Ui<'_>, state: &mut PageState) {
    let points = state.history.clone();
    if points.is_empty() {
        return;
    }

    let (show_surface, show_dew, show_off, show_on, show_cooling) = (
        state.show_surface,
        state.show_dew_point,
        state.show_off_threshold,
        state.show_on_threshold,
        state.show_cooling,
    );

    let pointer = ui.pointer();
    let hovered_rel_x = if state.chart_hovered {
        pointer.map(|(x, _)| x - state.chart_rect.0)
    } else {
        None
    };

    let (min_c, max_c) = compute_bounds(&points, show_surface, show_dew, show_off, show_on);
    let hover_index = hovered_rel_x.and_then(|rel_x| {
        let w = state.chart_rect.2;
        let pad_l = 48.0;
        let pad_r = 16.0;
        let plot_w = (w - pad_l - pad_r).max(1.0);
        if rel_x < pad_l || rel_x > pad_l + plot_w {
            return None;
        }
        if points.len() == 1 {
            return Some(0);
        }
        let frac = ((rel_x - pad_l) / plot_w).clamp(0.0, 1.0);
        let idx = (frac * (points.len() - 1) as f32).round() as usize;
        Some(idx.min(points.len() - 1))
    });

    let resp = ui
        .canvas(Sizing::FILL, 240)
        .track_pointer()
        .aria_label("SmartBird 温度与露点阈值曲线")
        .paint(|p| {
            let (w, h) = p.size();
            if w < 120.0 || h < 120.0 {
                return;
            }
            let t = *p.theme();
            p.rounded(Rect::new(0.0, 0.0, w, h), t.radius_lg, t.surface);
            let pad_l = 48.0_f32;
            let pad_r = 16.0_f32;
            let pad_t = 14.0_f32;
            let ribbon_h = if show_cooling { 18.0 } else { 0.0 };
            let pad_b = 26.0 + ribbon_h;
            let plot_w = (w - pad_l - pad_r).max(1.0);
            let plot_h = (h - pad_t - pad_b).max(1.0);

            let x_at = |i: usize| -> f32 {
                if points.len() <= 1 {
                    pad_l + plot_w * 0.5
                } else {
                    pad_l + (i as f32 / (points.len() - 1) as f32) * plot_w
                }
            };
            let y_at = |temp: f64| -> f32 {
                let norm = ((temp - min_c) / (max_c - min_c).max(0.1)) as f32;
                pad_t + plot_h * (1.0 - norm.clamp(0.0, 1.0))
            };

            // Horizontal grid lines + °C labels.
            let grid_steps = 4usize;
            let label_font = Font::mono(10.5);
            for step in 0..=grid_steps {
                let frac = step as f64 / grid_steps as f64;
                let temp = min_c + (max_c - min_c) * frac;
                let y = y_at(temp);
                p.line(
                    (pad_l, y),
                    (pad_l + plot_w, y),
                    1.0,
                    t.border.alpha(0.75),
                );
                let label = format!("{temp:.1}");
                let tw = p.measure(label_font, &label);
                p.text(
                    label_font,
                    ((pad_l - tw - 6.0).max(2.0), y - 6.0),
                    label,
                    t.muted_foreground,
                );
            }

            // Shaded hysteresis band between off and on thresholds.
            if show_off && show_on && points.len() >= 2 {
                let mut band = Path::new();
                let mut on_count = 0usize;
                for (i, pt) in points.iter().enumerate() {
                    if let Some(on_c) = pt.on_threshold_c {
                        let (x, y) = (x_at(i), y_at(on_c));
                        if on_count == 0 {
                            band.move_to(x, y);
                        } else {
                            band.line_to(x, y);
                        }
                        on_count += 1;
                    }
                }
                let mut off_count = 0usize;
                if on_count >= 2 {
                    for (i, pt) in points.iter().enumerate().rev() {
                        if let Some(off_c) = pt.off_threshold_c {
                            band.line_to(x_at(i), y_at(off_c));
                            off_count += 1;
                        }
                    }
                }
                if on_count >= 2 && off_count >= 2 {
                    band.close();
                    p.fill_path(&band, FillRule::NonZero, t.warning.alpha(0.09));
                }
            }

            // Cooling state ribbon at bottom.
            if show_cooling {
                let ry = pad_t + plot_h + 6.0;
                p.rounded(
                    Rect::new(pad_l, ry, plot_w, 10.0),
                    3.0,
                    t.muted,
                );
                let seg_w = if points.len() <= 1 {
                    plot_w
                } else {
                    (plot_w / (points.len() as f32)).max(2.0)
                };
                for (i, pt) in points.iter().enumerate() {
                    let color = match pt.cooling_enabled {
                        Some(true) => t.accent.alpha(0.85),
                        Some(false) => t.success.alpha(0.35),
                        None => continue,
                    };
                    let sx = if points.len() <= 1 {
                        pad_l
                    } else {
                        (x_at(i) - seg_w * 0.5).max(pad_l)
                    };
                    let sw = seg_w.min(pad_l + plot_w - sx).max(1.0);
                    p.rect(Rect::new(sx, ry, sw, 10.0), color);
                }
            }

            let draw_series = |p: &mut cpui::Painter<'_>,
                               extract: &dyn Fn(&SamplePoint) -> Option<f64>,
                               width: f32,
                               color: Color,
                               dots: bool| {
                let mut path = Path::new();
                let mut in_seg = false;
                for (i, pt) in points.iter().enumerate() {
                    match extract(pt) {
                        Some(val) => {
                            let (x, y) = (x_at(i), y_at(val));
                            if !in_seg {
                                path.move_to(x, y);
                                in_seg = true;
                            } else {
                                path.line_to(x, y);
                            }
                            if dots && points.len() <= 48 {
                                p.circle((x, y), 2.5, 1.8, color);
                            }
                        }
                        None => {
                            in_seg = false;
                        }
                    }
                }
                p.stroke_path(&path, StrokeStyle::new(width), color);
            };

            if show_off {
                draw_series(p, &|pt| pt.off_threshold_c, 1.5, t.success, false);
            }
            if show_on {
                draw_series(p, &|pt| pt.on_threshold_c, 1.5, t.danger, false);
            }
            if show_dew {
                draw_series(p, &|pt| pt.dew_point_c, 1.8, t.warning, true);
            }
            if show_surface {
                draw_series(p, &|pt| pt.surface_c, 2.4, t.accent, true);
            }

            // Time labels.
            let time_font = Font::mono(10.5);
            let time_y = h - 16.0;
            if let Some(first) = points.first() {
                p.text(
                    time_font,
                    (pad_l, time_y),
                    short_timestamp(&first.timestamp),
                    t.muted_foreground,
                );
            }
            if points.len() >= 3 {
                let mid = &points[points.len() / 2];
                let lbl = short_timestamp(&mid.timestamp);
                let mw = p.measure(time_font, &lbl);
                p.text(
                    time_font,
                    (pad_l + (plot_w - mw) * 0.5, time_y),
                    lbl,
                    t.muted_foreground,
                );
            }
            if points.len() >= 2
                && let Some(last) = points.last()
            {
                let lbl = short_timestamp(&last.timestamp);
                let lw = p.measure(time_font, &lbl);
                p.text(
                    time_font,
                    (pad_l + plot_w - lw, time_y),
                    lbl,
                    t.muted_foreground,
                );
            }

            // Hover crosshair.
            if let Some(idx) = hover_index {
                let x = x_at(idx);
                p.line(
                    (x, pad_t),
                    (x, pad_t + plot_h),
                    1.0,
                    t.border_strong,
                );
                if show_surface
                    && let Some(v) = points[idx].surface_c
                {
                    p.circle((x, y_at(v)), 4.5, 2.0, t.accent);
                }
            }
        });

    let rect = resp.rect();
    state.chart_rect = (rect.x, rect.y, rect.w, rect.h);
    state.chart_hovered = resp.hovered();

    if let Some(pt) = hover_index.and_then(|i| points.get(i)).or_else(|| points.last()) {
        let mut details = vec![format!("采样 {}", short_timestamp(&pt.timestamp))];
        if let Some(v) = pt.surface_c {
            details.push(format!("表面 {v:.1} °C"));
        }
        if let Some(v) = pt.dew_point_c {
            details.push(format!("露点 {v:.1} °C"));
        }
        if let Some(v) = pt.off_threshold_c {
            details.push(format!("关闭阈值 {v:.1} °C"));
        }
        if let Some(v) = pt.on_threshold_c {
            details.push(format!("开启阈值 {v:.1} °C"));
        }
        details.push(cooling_label(pt.cooling_enabled).to_string());
        details.push(format!("设备 {}", pt.client_count));
        ui.text(details.join(" · "))
            .text_sm()
            .muted()
            .tabular_nums(true);
    }
}

fn compute_bounds(
    points: &[SamplePoint],
    show_surface: bool,
    show_dew: bool,
    show_off: bool,
    show_on: bool,
) -> (f64, f64) {
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    let mut push = |opt: Option<f64>| {
        if let Some(v) = opt
            && v.is_finite()
        {
            if v < min_v {
                min_v = v;
            }
            if v > max_v {
                max_v = v;
            }
        }
    };
    for pt in points {
        if show_surface {
            push(pt.surface_c);
        }
        if show_dew {
            push(pt.dew_point_c);
        }
        if show_off {
            push(pt.off_threshold_c);
        }
        if show_on {
            push(pt.on_threshold_c);
        }
    }
    if !min_v.is_finite() || !max_v.is_finite() {
        return (0.0, 50.0);
    }
    let span = (max_v - min_v).max(4.0);
    let pad = span * 0.12;
    (min_v - pad, max_v + pad)
}
