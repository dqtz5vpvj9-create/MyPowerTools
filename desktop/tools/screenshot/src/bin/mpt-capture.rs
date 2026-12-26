//! Standalone interactive capture & annotation binary (`mpt-capture`).
//!
//! Feature-guarded under `capture-bin` (`backend` + `ui`). Never auto-captures on its own:
//! launched only by an explicit user action. Checks OS screen capture permissions honestly,
//! renders a frameless topmost CPUI overlay, and handles Copy, Copy & Paste, Save, and Cancel.

#![cfg_attr(windows, windows_subsystem = "windows")]

use cpui::{App, Options, Ui};
use mpt_screenshot::capture::{
    NativeCaptureProvider, SystemCaptureProvider, capture_display_or_virtual, check_permissions,
    encode_rgba, save_capture_file,
};
use mpt_screenshot::clipboard::write_clipboard_png;
use mpt_screenshot::overlay::{CaptureMode, CaptureOverlay, OverlayOutcome};
use mpt_screenshot::shortcut::send_shortcut;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOptions {
    mode: CaptureMode,
    display_id: Option<String>,
    output_path: Option<PathBuf>,
    copy_to_clipboard: bool,
    paste_after: bool,
    paste_shortcut: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Run(CliOptions),
    Help,
}

fn default_paste_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd+V"
    } else {
        "Ctrl+V"
    }
}

fn emit_json(payload: &Value) {
    let _ = writeln!(std::io::stdout(), "{payload}");
}

fn parse_args_from<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut opts = CliOptions {
        mode: CaptureMode::Region,
        display_id: None,
        output_path: None,
        copy_to_clipboard: true,
        paste_after: false,
        paste_shortcut: None,
    };
    let mut iter = args.into_iter().map(|s| -> String { s.into() });
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--mode" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "Missing value for --mode.".to_string())?;
                opts.mode = match val.trim().to_ascii_lowercase().as_str() {
                    "region" => CaptureMode::Region,
                    "window" => CaptureMode::Window,
                    "fullscreen" | "full" => CaptureMode::Fullscreen,
                    other => return Err(format!("Unsupported mode '{other}'.")),
                };
            }
            "--display" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "Missing value for --display.".to_string())?;
                opts.display_id = (!val.trim().is_empty()).then(|| val.trim().to_string());
            }
            "--output" | "-o" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "Missing value for --output.".to_string())?;
                opts.output_path = (!val.trim().is_empty()).then(|| PathBuf::from(val));
            }
            "--no-clipboard" => {
                opts.copy_to_clipboard = false;
            }
            "--paste" => {
                opts.paste_after = true;
            }
            "--paste-shortcut" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "Missing value for --paste-shortcut.".to_string())?;
                opts.paste_shortcut = (!val.trim().is_empty()).then(|| val.trim().to_string());
            }
            "--help" | "-h" => return Ok(CliAction::Help),
            other => return Err(format!("Unknown argument '{other}'.")),
        }
    }
    Ok(CliAction::Run(opts))
}

struct CaptureOutcomeSlot {
    payload: Value,
    should_paste: bool,
}

struct CaptureApp {
    overlay: CaptureOverlay,
    opts: CliOptions,
    result_slot: Arc<Mutex<Option<CaptureOutcomeSlot>>>,
    finished: bool,
}

impl App for CaptureApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if self.finished {
            ui.quit();
            return;
        }
        match self.overlay.show(ui) {
            OverlayOutcome::None => {}
            OverlayOutcome::Cancel => {
                self.store(json!({ "cancelled": true }), false);
                ui.quit();
            }
            OverlayOutcome::Copy(img) => {
                let res = finish_copy(&img, false, &self.opts);
                let should_paste = self.opts.paste_after
                    && res.get("copied").and_then(Value::as_bool) == Some(true);
                self.store(res, should_paste);
                ui.quit();
            }
            OverlayOutcome::CopyAndPaste(img) => {
                let res = finish_copy(&img, true, &self.opts);
                let should_paste = res.get("copied").and_then(Value::as_bool) == Some(true);
                self.store(res, should_paste);
                ui.quit();
            }
            OverlayOutcome::Save { image, path } => {
                let res = finish_save(&image, path.as_deref(), &self.opts);
                self.store(res, false);
                ui.quit();
            }
        }
    }
}

impl CaptureApp {
    fn store(&mut self, payload: Value, should_paste: bool) {
        self.finished = true;
        *self.result_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(CaptureOutcomeSlot {
            payload,
            should_paste,
        });
    }
}

fn maybe_copy_png<F>(
    should_copy: bool,
    png: &[u8],
    img: &mpt_screenshot::annotate::RgbaBuffer,
    copy_fn: F,
) -> (bool, Option<String>)
where
    F: FnOnce(&[u8], &mpt_screenshot::annotate::RgbaBuffer) -> Result<(), String>,
{
    if !should_copy {
        return (false, None);
    }
    match copy_fn(png, img) {
        Ok(()) => (true, None),
        Err(err) => (false, Some(err)),
    }
}

fn finish_copy(
    img: &mpt_screenshot::annotate::RgbaBuffer,
    paste_requested: bool,
    opts: &CliOptions,
) -> Value {
    finish_copy_with(img, paste_requested, opts, |png, buf| {
        write_clipboard_png(png, buf).map_err(|e| e.to_string())
    })
}

fn finish_copy_with<F>(
    img: &mpt_screenshot::annotate::RgbaBuffer,
    paste_requested: bool,
    opts: &CliOptions,
    copy_fn: F,
) -> Value
where
    F: FnOnce(&[u8], &mpt_screenshot::annotate::RgbaBuffer) -> Result<(), String>,
{
    match encode_rgba(img, "png", 90) {
        Ok((png, _)) => {
            let (copied, copy_error) =
                maybe_copy_png(opts.copy_to_clipboard || paste_requested, &png, img, copy_fn);
            let saved = opts
                .output_path
                .as_deref()
                .map(|p| save_capture_file(&png, Some(p), None, "png"));
            json!({
                "cancelled": false,
                "action": if paste_requested { "copy-and-paste" } else { "copy" },
                "width": img.width,
                "height": img.height,
                "sizeBytes": png.len(),
                "copied": copied,
                "copyError": copy_error,
                "savedPath": saved.as_ref().and_then(|r| r.as_ref().ok()).map(|p| p.display().to_string()),
                "saveError": saved.and_then(|r| r.err()).map(|e| e.to_string()),
            })
        }
        Err(err) => json!({
            "cancelled": false,
            "error": err.to_string(),
        }),
    }
}

fn finish_save(
    img: &mpt_screenshot::annotate::RgbaBuffer,
    path: Option<&Path>,
    opts: &CliOptions,
) -> Value {
    finish_save_with(img, path, opts, |png, buf| {
        write_clipboard_png(png, buf).map_err(|e| e.to_string())
    })
}

fn finish_save_with<F>(
    img: &mpt_screenshot::annotate::RgbaBuffer,
    path: Option<&Path>,
    opts: &CliOptions,
    copy_fn: F,
) -> Value
where
    F: FnOnce(&[u8], &mpt_screenshot::annotate::RgbaBuffer) -> Result<(), String>,
{
    match encode_rgba(img, "png", 90) {
        Ok((png, ext)) => {
            let saved = save_capture_file(&png, path, None, ext);
            let (copied, copy_error) = maybe_copy_png(opts.copy_to_clipboard, &png, img, copy_fn);
            json!({
                "cancelled": false,
                "action": "save",
                "width": img.width,
                "height": img.height,
                "sizeBytes": png.len(),
                "copied": copied,
                "copyError": copy_error,
                "savedPath": saved.as_ref().ok().map(|p| p.display().to_string()),
                "error": saved.err().map(|e| e.to_string()),
            })
        }
        Err(err) => json!({
            "cancelled": false,
            "error": err.to_string(),
        }),
    }
}

fn main() {
    let opts = match parse_args_from(std::env::args().skip(1)) {
        Ok(CliAction::Run(o)) => o,
        Ok(CliAction::Help) => {
            let _ = writeln!(
                std::io::stdout(),
                "mpt-capture [--mode region|window|fullscreen] [--display <id>] [--output <path>] [--no-clipboard] [--paste] [--paste-shortcut <gesture>]"
            );
            return;
        }
        Err(msg) => {
            emit_json(&json!({ "error": msg }));
            std::process::exit(2);
        }
    };

    let perms = check_permissions(false);
    if !perms.screen_capture {
        emit_json(&json!({
            "error": format!("[MPT_PERMISSION_DENIED] {}", perms.hint),
            "permissions": perms,
        }));
        std::process::exit(3);
    }

    let provider = SystemCaptureProvider;
    let (rect, image) = match capture_display_or_virtual(&provider, opts.display_id.as_deref()) {
        Ok(pair) => pair,
        Err(err) => {
            emit_json(&json!({ "error": err.to_string() }));
            std::process::exit(1);
        }
    };
    let windows = provider.list_windows().unwrap_or_default();

    let (logical_x, logical_y, logical_w, logical_h) = provider
        .list_displays()
        .ok()
        .and_then(|list| {
            list.into_iter().find(|d| d.bounds == rect).map(|d| {
                (
                    d.logical_x as f32,
                    d.logical_y as f32,
                    d.logical_width.max(320.0) as f32,
                    d.logical_height.max(240.0) as f32,
                )
            })
        })
        .unwrap_or((
            rect.x as f32,
            rect.y as f32,
            (rect.width.max(320)) as f32,
            (rect.height.max(240)) as f32,
        ));

    let default_save = opts.output_path.clone();
    let mode = opts.mode;
    let paste_shortcut = opts
        .paste_shortcut
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_paste_shortcut())
        .to_string();

    let overlay = CaptureOverlay::new(image, (rect.x, rect.y), windows, mode)
        .with_capture_space_size(rect.width, rect.height)
        .with_default_save_path(default_save);

    let options = Options::new("MyPowerTools 截图")
        .position(logical_x, logical_y)
        .size(logical_w, logical_h)
        .decorations(false)
        .always_on_top(true)
        .resizable(false)
        .skip_taskbar(true);

    let result_slot = Arc::new(Mutex::new(None));
    let app = CaptureApp {
        overlay,
        opts,
        result_slot: result_slot.clone(),
        finished: false,
    };

    if let Err(err) = cpui::run(options, app) {
        emit_json(&json!({ "error": err.to_string() }));
        std::process::exit(1);
    }

    let slot = result_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut outcome) = slot {
        if outcome.should_paste {
            // Wait briefly for the previous foreground app to reclaim focus after the overlay exits.
            std::thread::sleep(Duration::from_millis(120));
            let cancel = CancellationToken::new();
            let paste_res = send_shortcut(&paste_shortcut, &cancel);
            if let Some(obj) = outcome.payload.as_object_mut() {
                obj.insert("pasteShortcut".to_string(), json!(paste_shortcut));
                obj.insert("pasteSent".to_string(), json!(paste_res.is_ok()));
                obj.insert("pasteError".to_string(), json!(paste_res.err()));
            }
        }
        emit_json(&outcome.payload);
    } else {
        emit_json(&json!({ "cancelled": true }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpt_screenshot::annotate::RgbaBuffer;

    #[test]
    fn parse_args_matches_caller_flags_and_normalizes_blanks() {
        let CliAction::Run(opts) = parse_args_from([
            "--mode",
            "window",
            "--display",
            " main ",
            "--output",
            "   ",
            "--no-clipboard",
            "--paste",
            "--paste-shortcut",
            "",
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(opts.mode, CaptureMode::Window);
        assert_eq!(opts.display_id.as_deref(), Some("main"));
        assert_eq!(opts.output_path, None);
        assert!(!opts.copy_to_clipboard);
        assert!(opts.paste_after);
        assert_eq!(opts.paste_shortcut, None);
        assert_eq!(parse_args_from(["--help"]), Ok(CliAction::Help));
        assert!(parse_args_from(["--mode", ""]).is_err());
        assert!(parse_args_from(["--output"]).is_err());
    }

    #[test]
    fn finish_copy_and_save_report_clipboard_honestly() {
        let img = RgbaBuffer::new_filled(4, 3, [10, 20, 30, 255]).unwrap();
        let no_clip = CliOptions {
            copy_to_clipboard: false,
            paste_after: true,
            ..Default::default()
        };
        let mut called = false;
        let res = finish_copy_with(&img, false, &no_clip, |_, _| {
            called = true;
            Ok(())
        });
        assert!(!called);
        assert_eq!(res["copied"], false);
        assert!(res["copyError"].is_null());

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("saved.png");
        let saved = finish_save_with(&img, Some(&out), &no_clip, |_, _| {
            panic!("must not touch clipboard with --no-clipboard");
        });
        assert_eq!(saved["copied"], false);
        assert!(out.is_file());

        let with_clip = CliOptions {
            copy_to_clipboard: true,
            ..Default::default()
        };
        let failed = finish_copy_with(&img, true, &with_clip, |_, _| Err("busy".to_string()));
        assert_eq!(failed["action"], "copy-and-paste");
        assert_eq!(failed["copied"], false);
        assert_eq!(failed["copyError"], "busy");
    }
}
