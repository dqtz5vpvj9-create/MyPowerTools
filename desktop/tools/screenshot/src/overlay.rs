//! Interactive CPUI (`=0.4.3`) region / window / fullscreen capture and annotation overlay.
//!
//! Renders the frozen capture frame with zero per-frame allocations when idle, supports window
//! hover highlight, region drag + 8-handle resize, vector & privacy-redaction annotations
//! (Rect, Ellipse, Line, Arrow, Pen, Highlighter, Mosaic, Blur, Step), undo/redo, keyboard
//! shortcuts, copy, copy-and-paste, save dialog, and cancel.

use crate::annotate::{
    Annotation, AnnotationDocument, AnnotationTool, PixelRect, ResizeHandle, RgbaBuffer, RgbaColor,
    WindowInfo, apply_resize_handle, hit_test_region_handle, hit_test_window,
};
use cpui::{
    Bitmap, Color, FileDialog, FileDialogOutcome, Font, Key, Painter, Rect, Shortcut, Sizing, Ui,
};
use std::path::PathBuf;

const SAVE_DIALOG_KEY: &str = "mpt-capture-save-png";

const PRESET_COLORS: [RgbaColor; 7] = [
    RgbaColor::RED,
    RgbaColor::ORANGE,
    RgbaColor::YELLOW,
    RgbaColor::GREEN,
    RgbaColor::BLUE,
    RgbaColor::WHITE,
    RgbaColor::BLACK,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureMode {
    #[default]
    Region,
    Window,
    Fullscreen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayPhase {
    Selecting,
    Annotating,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayOutcome {
    None,
    Copy(RgbaBuffer),
    CopyAndPaste(RgbaBuffer),
    Save {
        image: RgbaBuffer,
        path: Option<PathBuf>,
    },
    Cancel,
}

#[derive(Debug, Clone)]
enum DragState {
    SelectingNew {
        start: (i32, i32),
        current: (i32, i32),
    },
    Resizing {
        handle: ResizeHandle,
        origin_rect: PixelRect,
        start: (i32, i32),
    },
    DrawingShape {
        tool: AnnotationTool,
        start: (i32, i32),
        current: (i32, i32),
    },
    DrawingStroke {
        tool: AnnotationTool,
        points: Vec<(i32, i32)>,
    },
}

pub struct CaptureOverlay {
    doc: AnnotationDocument,
    capture_origin: (i32, i32),
    capture_logical_size: (u32, u32),
    windows: Vec<WindowInfo>,
    exclude_window_ids: Vec<u64>,
    mode: CaptureMode,
    phase: OverlayPhase,
    tool: AnnotationTool,
    color: RgbaColor,
    stroke_width: u32,
    mosaic_block: u32,
    blur_radius: u32,
    filled: bool,
    hovered_window: Option<PixelRect>,
    drag: Option<DragState>,
    drag_active: bool,
    cached_revision: u64,
    cached_bitmap: Option<Bitmap>,
    pending_save_path: Option<PathBuf>,
    save_after_dialog: bool,
    pub status_hint: String,
}

impl CaptureOverlay {
    /// Creates an overlay over a user-captured buffer whose top-left sits at `capture_origin`
    /// in virtual desktop coordinates.
    pub fn new(
        capture: RgbaBuffer,
        capture_origin: (i32, i32),
        windows: Vec<WindowInfo>,
        initial_mode: CaptureMode,
    ) -> Self {
        let img_bounds = capture.bounds();
        let logical_size = (img_bounds.width, img_bounds.height);
        let mut doc = AnnotationDocument::new(capture);
        let phase = match initial_mode {
            CaptureMode::Fullscreen => {
                doc.set_selection(Some(img_bounds));
                OverlayPhase::Annotating
            }
            CaptureMode::Region | CaptureMode::Window => OverlayPhase::Selecting,
        };
        let mut overlay = Self {
            doc,
            capture_origin,
            capture_logical_size: logical_size,
            windows,
            exclude_window_ids: Vec::new(),
            mode: initial_mode,
            phase,
            tool: AnnotationTool::Rect,
            color: RgbaColor::RED,
            stroke_width: 3,
            mosaic_block: 10,
            blur_radius: 6,
            filled: false,
            hovered_window: None,
            drag: None,
            drag_active: false,
            cached_revision: 0,
            cached_bitmap: None,
            pending_save_path: None,
            save_after_dialog: false,
            status_hint: String::new(),
        };
        overlay.ensure_bitmap();
        overlay
    }

    pub fn with_excluded_windows(mut self, ids: Vec<u64>) -> Self {
        self.exclude_window_ids = ids;
        self
    }

    /// Sets the coordinate space bounds (in OS display coordinates) corresponding to `capture`.
    /// On macOS Retina displays, OS window bounds are reported in logical points while captured
    /// buffers are in physical pixels; setting this keeps hover highlights aligned 1:1.
    pub fn with_capture_space_size(mut self, width: u32, height: u32) -> Self {
        if width > 0 && height > 0 {
            self.capture_logical_size = (width, height);
        }
        self
    }

    pub fn with_default_save_path(mut self, path: Option<PathBuf>) -> Self {
        self.pending_save_path = path;
        self
    }

    pub fn phase(&self) -> OverlayPhase {
        self.phase
    }

    pub fn mode(&self) -> CaptureMode {
        self.mode
    }

    pub fn tool(&self) -> AnnotationTool {
        self.tool
    }

    pub fn document(&self) -> &AnnotationDocument {
        &self.doc
    }

    pub fn document_mut(&mut self) -> &mut AnnotationDocument {
        &mut self.doc
    }

    pub fn set_tool(&mut self, tool: AnnotationTool) {
        self.tool = tool;
    }

    pub fn set_color(&mut self, color: RgbaColor) {
        self.color = color;
    }

    pub fn set_selection(&mut self, rect: Option<PixelRect>) {
        self.doc.set_selection(rect);
        self.phase = if self.doc.selection().is_some() {
            OverlayPhase::Annotating
        } else {
            OverlayPhase::Selecting
        };
    }

    pub fn export_image(&self) -> RgbaBuffer {
        self.doc.render_export()
    }

    /// Renders one frame of the overlay and returns an outcome if the user completed or
    /// cancelled the capture.
    pub fn show(&mut self, ui: &mut Ui<'_>) -> OverlayOutcome {
        self.ensure_bitmap();

        let mut outcome = OverlayOutcome::None;

        // Keyboard shortcuts handled first so Esc/Undo/Redo work regardless of focus.
        if ui.take_key(Key::Escape) {
            if self.drag.is_some() {
                self.drag = None;
                self.drag_active = false;
            } else {
                return OverlayOutcome::Cancel;
            }
        }
        if ui.shortcut_pressed(Shortcut::command('z').shift())
            || ui.shortcut_pressed(Shortcut::command('y'))
        {
            self.doc.redo();
            self.ensure_bitmap();
        } else if ui.shortcut_pressed(Shortcut::command('z')) {
            self.doc.undo();
            self.ensure_bitmap();
        }
        if ui.shortcut_pressed(Shortcut::command('c')) || ui.take_key(Key::Enter) {
            if self.doc.selection().is_some() || self.mode == CaptureMode::Fullscreen {
                return OverlayOutcome::Copy(self.doc.render_export());
            }
        }
        if ui.shortcut_pressed(Shortcut::command('s')) {
            return self.trigger_save(ui);
        }

        if self.save_after_dialog
            && let Some(dialog_outcome) = ui.file_dialog_outcome(SAVE_DIALOG_KEY)
        {
            self.save_after_dialog = false;
            match dialog_outcome {
                FileDialogOutcome::Chosen(paths) => {
                    if let Some(first) = paths.into_iter().next() {
                        return OverlayOutcome::Save {
                            image: self.doc.render_export(),
                            path: Some(first.to_owned()),
                        };
                    }
                }
                FileDialogOutcome::Unavailable => {
                    return OverlayOutcome::Save {
                        image: self.doc.render_export(),
                        path: self.pending_save_path.clone(),
                    };
                }
                _ => {}
            }
        }

        let (img_w, img_h) = (self.doc.base().width, self.doc.base().height);
        let (win_w, win_h) = ui.window_size();
        let canvas_w = win_w.max(1.0);
        let canvas_h = win_h.max(1.0);

        let selection_copy = self.doc.selection();
        let hovered_copy = self.hovered_window;
        let phase_copy = self.phase;
        let draft_copy = self.drag.clone();
        let color_copy = self.color;
        let stroke_copy = self.stroke_width;
        let next_step_copy = self.doc.next_step_number();
        let bitmap_ref = self.cached_bitmap.clone();

        let mut canvas_resp = None;
        let t = ui.theme();

        ui.stack().w_fill().h_fill().children(|ui| {
            // Layer 0: frozen capture image with committed annotations baked in.
            if let Some(ref bm) = bitmap_ref {
                ui.image(bm).size(canvas_w, canvas_h).alt("截图画布");
            }

            // Layer 1: interactive overlay canvas (dimming mask, handles, live preview).
            let resp = ui
                .canvas(Sizing::FILL, Sizing::FILL)
                .focusable()
                .track_pointer()
                .paint(|p| {
                    let (pw, ph) = p.size();
                    paint_overlay(
                        p,
                        pw,
                        ph,
                        img_w,
                        img_h,
                        phase_copy,
                        selection_copy,
                        hovered_copy,
                        draft_copy.as_ref(),
                        color_copy,
                        stroke_copy,
                        next_step_copy,
                    );
                });
            canvas_resp = Some(resp);

            // Layer 2: top mode & status bar.
            ui.row()
                .absolute()
                .left(12)
                .top(12)
                .px(10)
                .py(6)
                .gap(8)
                .bg_surface()
                .rounded_md()
                .border(1, t.border_strong)
                .shadow(8, 1, t.shadow)
                .items_center()
                .children(|ui| {
                    if ui
                        .button("区域")
                        .small()
                        .variant(mode_variant(self.mode == CaptureMode::Region))
                        .clicked()
                    {
                        self.mode = CaptureMode::Region;
                        self.phase = OverlayPhase::Selecting;
                        self.hovered_window = None;
                    }
                    if ui
                        .button("窗口")
                        .small()
                        .variant(mode_variant(self.mode == CaptureMode::Window))
                        .clicked()
                    {
                        self.mode = CaptureMode::Window;
                        self.phase = OverlayPhase::Selecting;
                    }
                    if ui
                        .button("全屏")
                        .small()
                        .variant(mode_variant(self.mode == CaptureMode::Fullscreen))
                        .clicked()
                    {
                        self.mode = CaptureMode::Fullscreen;
                        self.doc.set_selection(Some(self.doc.base().bounds()));
                        self.phase = OverlayPhase::Annotating;
                    }

                    ui.vertical_separator();

                    if let Some(sel) = self.doc.selection() {
                        ui.text(format!("{} × {}", sel.width, sel.height))
                            .text_sm()
                            .mono();
                    } else {
                        ui.text(match self.mode {
                            CaptureMode::Window => "移动选择窗口并点击，Esc 取消",
                            CaptureMode::Fullscreen => "已选中全屏",
                            CaptureMode::Region => "拖动框选区域，Esc 取消",
                        })
                        .text_sm()
                        .muted();
                    }
                    if !self.status_hint.is_empty() {
                        ui.text(&self.status_hint).text_sm().muted();
                    }
                });

            // Layer 3: bottom annotation & output toolbar.
            ui.flow()
                .absolute()
                .left(12)
                .bottom(12)
                .p(6)
                .gap(4)
                .bg_surface()
                .rounded_md()
                .border(1, t.border_strong)
                .shadow(12, 2, t.shadow)
                .items_center()
                .children(|ui| {
                    self.render_tool_buttons(ui);
                    ui.vertical_separator();
                    self.render_color_swatches(ui);
                    ui.vertical_separator();

                    let can_undo = self.doc.can_undo();
                    let can_redo = self.doc.can_redo();
                    if ui.button("撤销").ghost().small().disabled(!can_undo).clicked() {
                        self.doc.undo();
                        self.ensure_bitmap();
                    }
                    if ui.button("重做").ghost().small().disabled(!can_redo).clicked() {
                        self.doc.redo();
                        self.ensure_bitmap();
                    }
                    if ui
                        .button("清空")
                        .ghost()
                        .small()
                        .disabled(!can_undo)
                        .clicked()
                    {
                        self.doc.clear_annotations();
                        self.ensure_bitmap();
                    }

                    ui.vertical_separator();

                    let has_sel = self.doc.selection().is_some()
                        || self.mode == CaptureMode::Fullscreen;
                    if ui
                        .button("保存")
                        .outline()
                        .small()
                        .disabled(!has_sel)
                        .clicked()
                    {
                        outcome = self.trigger_save(ui);
                    }
                    if ui
                        .button("复制并粘贴")
                        .outline()
                        .small()
                        .disabled(!has_sel)
                        .clicked()
                    {
                        outcome = OverlayOutcome::CopyAndPaste(self.doc.render_export());
                    }
                    if ui
                        .button("复制")
                        .primary()
                        .small()
                        .disabled(!has_sel)
                        .clicked()
                    {
                        outcome = OverlayOutcome::Copy(self.doc.render_export());
                    }
                    if ui.button("取消").danger().small().clicked() {
                        outcome = OverlayOutcome::Cancel;
                    }
                });
        });

        if !matches!(outcome, OverlayOutcome::None) {
            return outcome;
        }

        if let Some(resp) = canvas_resp {
            self.handle_canvas_pointer(ui, &resp);
        }

        OverlayOutcome::None
    }

    fn render_tool_buttons(&mut self, ui: &mut Ui<'_>) {
        const TOOLS: [(AnnotationTool, &str); 10] = [
            (AnnotationTool::Select, "选区"),
            (AnnotationTool::Rect, "矩形"),
            (AnnotationTool::Ellipse, "椭圆"),
            (AnnotationTool::Line, "直线"),
            (AnnotationTool::Arrow, "箭头"),
            (AnnotationTool::Pen, "画笔"),
            (AnnotationTool::Highlighter, "荧光"),
            (AnnotationTool::Mosaic, "马赛克"),
            (AnnotationTool::Blur, "模糊"),
            (AnnotationTool::Step, "序号"),
        ];
        for (tool, label) in TOOLS {
            if ui
                .button(label)
                .small()
                .variant(mode_variant(self.tool == tool))
                .clicked()
            {
                self.tool = tool;
                if tool == AnnotationTool::Select {
                    self.drag = None;
                }
            }
        }
    }

    fn render_color_swatches(&mut self, ui: &mut Ui<'_>) {
        for preset in PRESET_COLORS {
            let selected = self.color == preset;
            let swatch = ui
                .canvas(18, 18)
                .aria_label(preset.to_hex())
                .paint(|p| {
                    let c = Color {
                        r: f32::from(preset.r) / 255.0,
                        g: f32::from(preset.g) / 255.0,
                        b: f32::from(preset.b) / 255.0,
                        a: 1.0,
                    };
                    if selected {
                        p.rounded(
                            Rect::new(0.0, 0.0, 18.0, 18.0),
                            9.0,
                            p.theme().foreground,
                        );
                        p.rounded(Rect::new(2.0, 2.0, 14.0, 14.0), 7.0, p.theme().surface);
                        p.rounded(Rect::new(3.5, 3.5, 11.0, 11.0), 5.5, c);
                    } else {
                        p.rounded(Rect::new(1.0, 1.0, 16.0, 16.0), 8.0, p.theme().border);
                        p.rounded(Rect::new(2.0, 2.0, 14.0, 14.0), 7.0, c);
                    }
                });
            if swatch.clicked() {
                self.color = preset;
            }
        }
    }

    fn trigger_save(&mut self, ui: &mut Ui<'_>) -> OverlayOutcome {
        if let Some(path) = self.pending_save_path.clone() {
            return OverlayOutcome::Save {
                image: self.doc.render_export(),
                path: Some(path),
            };
        }
        self.save_after_dialog = true;
        ui.show_file_dialog(
            SAVE_DIALOG_KEY,
            FileDialog::save_file()
                .title("保存截图")
                .file_name("screenshot.png")
                .filter("PNG", &["png"]),
        );
        OverlayOutcome::None
    }

    fn handle_canvas_pointer(&mut self, ui: &mut Ui<'_>, resp: &cpui::Response) {
        let rect = resp.rect();
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let img_w = self.doc.base().width;
        let img_h = self.doc.base().height;
        let img_bounds = self.doc.base().bounds();

        let pointer_img = ui
            .pointer()
            .map(|(wx, wy)| screen_to_image(wx - rect.x, wy - rect.y, rect.w, rect.h, img_w, img_h));

        // Update hover highlight for window selection mode.
        if self.phase == OverlayPhase::Selecting
            && self.mode == CaptureMode::Window
            && self.drag.is_none()
        {
            self.hovered_window = pointer_img.and_then(|(ix, iy)| {
                let sx = f64::from(self.capture_logical_size.0) / f64::from(img_w.max(1));
                let sy = f64::from(self.capture_logical_size.1) / f64::from(img_h.max(1));
                let inv_x = f64::from(img_w.max(1)) / f64::from(self.capture_logical_size.0.max(1));
                let inv_y = f64::from(img_h.max(1)) / f64::from(self.capture_logical_size.1.max(1));
                let desktop_x = self
                    .capture_origin
                    .0
                    .saturating_add((f64::from(ix) * sx).round() as i32);
                let desktop_y = self
                    .capture_origin
                    .1
                    .saturating_add((f64::from(iy) * sy).round() as i32);
                hit_test_window(&self.windows, desktop_x, desktop_y, &self.exclude_window_ids)
                    .map(|w| {
                        let rel_x = f64::from(w.bounds.x.saturating_sub(self.capture_origin.0));
                        let rel_y = f64::from(w.bounds.y.saturating_sub(self.capture_origin.1));
                        PixelRect::new(
                            (rel_x * inv_x).round() as i32,
                            (rel_y * inv_y).round() as i32,
                            (f64::from(w.bounds.width) * inv_x).round().max(0.0) as u32,
                            (f64::from(w.bounds.height) * inv_y).round().max(0.0) as u32,
                        )
                        .clamp_to(img_bounds)
                    })
                    .filter(|r| !r.is_empty())
            });
        }

        if resp.pressed() && !self.drag_active {
            if let Some((ix, iy)) = pointer_img {
                self.drag_active = true;
                self.on_pointer_down(ix, iy);
            }
        } else if resp.pressed() && self.drag_active {
            if let Some((ix, iy)) = pointer_img {
                self.on_pointer_move(ix, iy);
            }
        } else if resp.released() && self.drag_active {
            self.drag_active = false;
            if let Some((ix, iy)) = pointer_img {
                self.on_pointer_move(ix, iy);
            }
            self.on_pointer_up();
        }
    }

    fn on_pointer_down(&mut self, ix: i32, iy: i32) {
        if self.phase == OverlayPhase::Selecting {
            if self.mode == CaptureMode::Window
                && let Some(win_rect) = self.hovered_window
            {
                self.doc.set_selection(Some(win_rect));
                self.phase = OverlayPhase::Annotating;
                return;
            }
            self.drag = Some(DragState::SelectingNew {
                start: (ix, iy),
                current: (ix, iy),
            });
            return;
        }

        if self.tool == AnnotationTool::Select {
            if let Some(sel) = self.doc.selection()
                && let Some(handle) = hit_test_region_handle(sel, ix, iy, 10)
            {
                self.drag = Some(DragState::Resizing {
                    handle,
                    origin_rect: sel,
                    start: (ix, iy),
                });
            }
            return;
        }

        match self.tool {
            AnnotationTool::Step => {
                let num = self.doc.next_step_number();
                self.doc.push(Annotation::Step {
                    x: ix,
                    y: iy,
                    number: num,
                    color: self.color,
                    radius: 14,
                });
                self.ensure_bitmap();
                self.drag = None;
            }
            AnnotationTool::Pen | AnnotationTool::Highlighter => {
                self.drag = Some(DragState::DrawingStroke {
                    tool: self.tool,
                    points: vec![(ix, iy)],
                });
            }
            other => {
                self.drag = Some(DragState::DrawingShape {
                    tool: other,
                    start: (ix, iy),
                    current: (ix, iy),
                });
            }
        }
    }

    fn on_pointer_move(&mut self, ix: i32, iy: i32) {
        let bounds = self.doc.base().bounds();
        let Some(ref mut drag) = self.drag else {
            return;
        };
        match drag {
            DragState::SelectingNew { current, .. } => {
                *current = (ix, iy);
            }
            DragState::Resizing {
                handle,
                origin_rect,
                start,
            } => {
                let updated = apply_resize_handle(
                    *origin_rect,
                    *handle,
                    ix - start.0,
                    iy - start.1,
                    bounds,
                );
                self.doc.set_selection(Some(updated));
            }
            DragState::DrawingShape { current, .. } => {
                *current = (ix, iy);
            }
            DragState::DrawingStroke { points, .. } => {
                if points.last().copied() != Some((ix, iy)) {
                    points.push((ix, iy));
                }
            }
        }
    }

    fn on_pointer_up(&mut self) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        let bounds = self.doc.base().bounds();
        match drag {
            DragState::SelectingNew { start, current } => {
                let rect =
                    PixelRect::from_points(start.0, start.1, current.0, current.1).clamp_to(bounds);
                if rect.width >= 4 && rect.height >= 4 {
                    self.doc.set_selection(Some(rect));
                    self.phase = OverlayPhase::Annotating;
                }
            }
            DragState::Resizing { .. } => {
                // Selection already updated continuously during drag.
            }
            DragState::DrawingShape {
                tool,
                start,
                current,
            } => {
                if let Some(ann) = self.build_shape_annotation(tool, start, current) {
                    self.doc.push(ann);
                    self.ensure_bitmap();
                }
            }
            DragState::DrawingStroke { tool, points } => {
                if !points.is_empty() {
                    let ann = match tool {
                        AnnotationTool::Highlighter => Annotation::Highlighter {
                            points,
                            color: RgbaColor::rgba(self.color.r, self.color.g, self.color.b, 110),
                            stroke_width: (self.stroke_width * 5).clamp(12, 48),
                        },
                        _ => Annotation::Pen {
                            points,
                            color: self.color,
                            stroke_width: self.stroke_width,
                        },
                    };
                    self.doc.push(ann);
                    self.ensure_bitmap();
                }
            }
        }
    }

    fn build_shape_annotation(
        &self,
        tool: AnnotationTool,
        start: (i32, i32),
        current: (i32, i32),
    ) -> Option<Annotation> {
        let rect = PixelRect::from_points(start.0, start.1, current.0, current.1);
        match tool {
            AnnotationTool::Rect if !rect.is_empty() => Some(Annotation::Rect {
                rect,
                color: self.color,
                stroke_width: self.stroke_width,
                filled: self.filled,
            }),
            AnnotationTool::Ellipse if !rect.is_empty() => Some(Annotation::Ellipse {
                rect,
                color: self.color,
                stroke_width: self.stroke_width,
                filled: self.filled,
            }),
            AnnotationTool::Line => Some(Annotation::Line {
                x0: start.0,
                y0: start.1,
                x1: current.0,
                y1: current.1,
                color: self.color,
                stroke_width: self.stroke_width,
            }),
            AnnotationTool::Arrow => Some(Annotation::Arrow {
                x0: start.0,
                y0: start.1,
                x1: current.0,
                y1: current.1,
                color: self.color,
                stroke_width: self.stroke_width,
            }),
            AnnotationTool::Mosaic if !rect.is_empty() => Some(Annotation::Mosaic {
                rect,
                block_size: self.mosaic_block,
            }),
            AnnotationTool::Blur if !rect.is_empty() => Some(Annotation::Blur {
                rect,
                radius: self.blur_radius,
            }),
            _ => None,
        }
    }

    fn ensure_bitmap(&mut self) {
        let rev = self.doc.paint_revision();
        if self.cached_revision == rev && self.cached_bitmap.is_some() {
            return;
        }
        let rendered = self.doc.render_full();
        self.cached_bitmap = Bitmap::from_rgba(rendered.width, rendered.height, rendered.pixels);
        self.cached_revision = rev;
    }
}

fn mode_variant(active: bool) -> cpui::ButtonVariant {
    if active {
        cpui::ButtonVariant::Primary
    } else {
        cpui::ButtonVariant::Ghost
    }
}

fn screen_to_image(lx: f32, ly: f32, cw: f32, ch: f32, iw: u32, ih: u32) -> (i32, i32) {
    let fx = (lx / cw).clamp(0.0, 1.0) * iw as f32;
    let fy = (ly / ch).clamp(0.0, 1.0) * ih as f32;
    (
        fx.round().clamp(0.0, iw as f32) as i32,
        fy.round().clamp(0.0, ih as f32) as i32,
    )
}

fn image_to_canvas(ix: i32, iy: i32, cw: f32, ch: f32, iw: u32, ih: u32) -> (f32, f32) {
    let sx = cw / iw.max(1) as f32;
    let sy = ch / ih.max(1) as f32;
    (ix as f32 * sx, iy as f32 * sy)
}

fn rect_to_canvas(r: PixelRect, cw: f32, ch: f32, iw: u32, ih: u32) -> Rect {
    let (x0, y0) = image_to_canvas(r.x, r.y, cw, ch, iw, ih);
    let (x1, y1) = image_to_canvas(
        r.x.saturating_add(r.width as i32),
        r.y.saturating_add(r.height as i32),
        cw,
        ch,
        iw,
        ih,
    );
    Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

#[allow(clippy::too_many_arguments)]
fn paint_overlay(
    p: &mut Painter<'_>,
    cw: f32,
    ch: f32,
    iw: u32,
    ih: u32,
    phase: OverlayPhase,
    selection: Option<PixelRect>,
    hovered_window: Option<PixelRect>,
    drag: Option<&DragState>,
    color: RgbaColor,
    stroke_width: u32,
    next_step: u32,
) {
    let dim = Color::hex(0x000000).alpha(0.45);
    let accent = p.theme().accent;

    let active_sel = match drag {
        Some(DragState::SelectingNew { start, current }) => {
            Some(PixelRect::from_points(start.0, start.1, current.0, current.1))
        }
        _ => selection.or(hovered_window),
    };

    if let Some(sel) = active_sel.filter(|r| !r.is_empty()) {
        let cr = rect_to_canvas(sel, cw, ch, iw, ih);
        // 4 dimming bands around the selected region.
        p.rect(Rect::new(0.0, 0.0, cw, cr.y.max(0.0)), dim);
        p.rect(
            Rect::new(0.0, cr.bottom(), cw, (ch - cr.bottom()).max(0.0)),
            dim,
        );
        p.rect(Rect::new(0.0, cr.y, cr.x.max(0.0), cr.h), dim);
        p.rect(
            Rect::new(cr.right(), cr.y, (cw - cr.right()).max(0.0), cr.h),
            dim,
        );

        // Selection border.
        let border = 2.0;
        p.rect(Rect::new(cr.x, cr.y, cr.w, border), accent);
        p.rect(Rect::new(cr.x, cr.bottom() - border, cr.w, border), accent);
        p.rect(Rect::new(cr.x, cr.y, border, cr.h), accent);
        p.rect(Rect::new(cr.right() - border, cr.y, border, cr.h), accent);

        // 8 resize handles when in annotating phase.
        if phase == OverlayPhase::Annotating {
            let hs = 8.0;
            let mid_x = cr.x + cr.w / 2.0;
            let mid_y = cr.y + cr.h / 2.0;
            for (hx, hy) in [
                (cr.x, cr.y),
                (mid_x, cr.y),
                (cr.right(), cr.y),
                (cr.right(), mid_y),
                (cr.right(), cr.bottom()),
                (mid_x, cr.bottom()),
                (cr.x, cr.bottom()),
                (cr.x, mid_y),
            ] {
                p.rounded(
                    Rect::new(hx - hs / 2.0, hy - hs / 2.0, hs, hs),
                    2.0,
                    Color::hex(0xffffff),
                );
                p.rounded(
                    Rect::new(hx - hs / 2.0 + 1.0, hy - hs / 2.0 + 1.0, hs - 2.0, hs - 2.0),
                    1.0,
                    accent,
                );
            }
        }

        // Dimension readout pill above selection.
        let label = format!("{} × {}", sel.width, sel.height);
        let pill_w = p.measure(Font::mono(12.0), &label) + 12.0;
        let pill_y = if cr.y >= 26.0 { cr.y - 24.0 } else { cr.y + 4.0 };
        p.rounded(
            Rect::new(cr.x, pill_y, pill_w, 20.0),
            4.0,
            Color::hex(0x18181b).alpha(0.85),
        );
        p.text(
            Font::mono(12.0),
            (cr.x + 6.0, pill_y + 3.0),
            &label,
            Color::hex(0xffffff),
        );
    } else {
        p.rect(Rect::new(0.0, 0.0, cw, ch), dim);
    }

    // Live in-progress annotation preview.
    let preview_color = Color {
        r: f32::from(color.r) / 255.0,
        g: f32::from(color.g) / 255.0,
        b: f32::from(color.b) / 255.0,
        a: f32::from(color.a) / 255.0,
    };
    let w = stroke_width.max(1) as f32;
    match drag {
        Some(DragState::DrawingShape {
            tool,
            start,
            current,
        }) => {
            let r = rect_to_canvas(
                PixelRect::from_points(start.0, start.1, current.0, current.1),
                cw,
                ch,
                iw,
                ih,
            );
            let a = image_to_canvas(start.0, start.1, cw, ch, iw, ih);
            let b = image_to_canvas(current.0, current.1, cw, ch, iw, ih);
            match tool {
                AnnotationTool::Rect | AnnotationTool::Mosaic | AnnotationTool::Blur => {
                    let c = match tool {
                        AnnotationTool::Mosaic => Color::hex(0x3b82f6).alpha(0.35),
                        AnnotationTool::Blur => Color::hex(0x10b981).alpha(0.35),
                        _ => preview_color,
                    };
                    p.line((r.x, r.y), (r.right(), r.y), w, c);
                    p.line((r.right(), r.y), (r.right(), r.bottom()), w, c);
                    p.line((r.right(), r.bottom()), (r.x, r.bottom()), w, c);
                    p.line((r.x, r.bottom()), (r.x, r.y), w, c);
                }
                AnnotationTool::Ellipse => {
                    let cx = r.x + r.w / 2.0;
                    let cy = r.y + r.h / 2.0;
                    p.circle((cx, cy), (r.w.min(r.h) / 2.0).max(1.0), w, preview_color);
                }
                AnnotationTool::Line | AnnotationTool::Arrow => {
                    p.line(a, b, w, preview_color);
                }
                _ => {}
            }
        }
        Some(DragState::DrawingStroke { tool, points }) => {
            let c = if *tool == AnnotationTool::Highlighter {
                preview_color.alpha(0.42)
            } else {
                preview_color
            };
            let lw = if *tool == AnnotationTool::Highlighter {
                (w * 5.0).clamp(12.0, 48.0)
            } else {
                w
            };
            for pair in points.windows(2) {
                let p0 = image_to_canvas(pair[0].0, pair[0].1, cw, ch, iw, ih);
                let p1 = image_to_canvas(pair[1].0, pair[1].1, cw, ch, iw, ih);
                p.line(p0, p1, lw, c);
            }
        }
        _ => {
            let _ = next_step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen, Theme};

    struct Harness {
        overlay: CaptureOverlay,
        last_outcome: OverlayOutcome,
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let out = self.overlay.show(ui);
            if !matches!(out, OverlayOutcome::None) {
                self.last_outcome = out;
            }
        }
    }

    fn synthetic_capture() -> RgbaBuffer {
        let mut buf = RgbaBuffer::new_filled(400, 300, [240, 240, 245, 255]).unwrap();
        for y in 40..120 {
            for x in 50..180 {
                buf.put_pixel(x, y, [30, 80, 160, 255]);
            }
        }
        buf
    }

    #[test]
    fn offscreen_region_select_annotate_undo_redo_and_copy() {
        let windows = vec![WindowInfo {
            id: 42,
            title: "Demo Window".to_string(),
            owner_name: "demo".to_string(),
            bounds: PixelRect::new(50, 40, 130, 80),
            z_order: 0,
            is_minimized: false,
        }];
        let mut app = Harness {
            overlay: CaptureOverlay::new(
                synthetic_capture(),
                (0, 0),
                windows,
                CaptureMode::Region,
            ),
            last_outcome: OverlayOutcome::None,
        };
        let mut target = Offscreen::new(400.0, 300.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());

        // Initial layout frame renders cleanly with zero panics.
        let frame = ctx.frame(&mut target, &mut app);
        assert!(frame.drawn);
        assert_eq!(app.overlay.phase(), OverlayPhase::Selecting);

        // Programmatic drag on region selects and enters Annotating phase.
        app.overlay.on_pointer_down(40, 50);
        app.overlay.on_pointer_move(240, 200);
        app.overlay.on_pointer_up();
        assert_eq!(app.overlay.phase(), OverlayPhase::Annotating);
        assert_eq!(
            app.overlay.document().selection(),
            Some(PixelRect::new(40, 50, 200, 150))
        );

        // Annotate rectangle + arrow + mosaic, verify undo/redo.
        app.overlay.set_tool(AnnotationTool::Rect);
        app.overlay.set_color(RgbaColor::RED);
        app.overlay.on_pointer_down(60, 70);
        app.overlay.on_pointer_move(120, 130);
        app.overlay.on_pointer_up();

        app.overlay.set_tool(AnnotationTool::Step);
        app.overlay.on_pointer_down(90, 90);
        assert_eq!(app.overlay.document().annotations().len(), 2);

        app.overlay.document_mut().undo();
        assert_eq!(app.overlay.document().annotations().len(), 1);
        app.overlay.document_mut().redo();
        assert_eq!(app.overlay.document().annotations().len(), 2);

        // Render annotated frame offscreen under dark theme and 2x scale.
        let mut target_2x = Offscreen::new(400.0, 300.0, 2.0).unwrap();
        let mut ctx_dark = Context::new(Theme::dark());
        ctx_dark.frame(&mut target_2x, &mut app);
        assert_eq!(target_2x.snapshot().width, 800);

        // Enter emits OverlayOutcome::Copy with cropped & annotated image.
        ctx.input.push_key(Key::Enter);
        ctx.frame(&mut target, &mut app);
        match &app.last_outcome {
            OverlayOutcome::Copy(img) => {
                assert_eq!((img.width, img.height), (200, 150));
                // (60, 70) in base maps to (20, 20) in cropped selection.
                assert_eq!(img.get_pixel(20, 20), Some(RgbaColor::RED.to_array()));
            }
            other => panic!("Expected Copy outcome, got {other:?}"),
        }
    }

    #[test]
    fn offscreen_window_mode_click_and_escape_cancel() {
        let windows = vec![WindowInfo {
            id: 7,
            title: "Editor".to_string(),
            owner_name: "code".to_string(),
            bounds: PixelRect::new(100, 100, 150, 100),
            z_order: 0,
            is_minimized: false,
        }];
        let mut app = Harness {
            overlay: CaptureOverlay::new(
                synthetic_capture(),
                (0, 0),
                windows,
                CaptureMode::Window,
            ),
            last_outcome: OverlayOutcome::None,
        };
        let mut target = Offscreen::new(400.0, 300.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());

        ctx.frame(&mut target, &mut app);
        ctx.input.pointer = Some((120.0, 120.0));
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.overlay.hovered_window,
            Some(PixelRect::new(100, 100, 150, 100))
        );

        app.overlay.on_pointer_down(120, 120);
        assert_eq!(app.overlay.phase(), OverlayPhase::Annotating);
        assert_eq!(
            app.overlay.document().selection(),
            Some(PixelRect::new(100, 100, 150, 100))
        );

        ctx.input.push_key(Key::Escape);
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.last_outcome, OverlayOutcome::Cancel);
    }
}
