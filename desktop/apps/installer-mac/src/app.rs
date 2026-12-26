//! CPUI `0.4.3` window and application wiring for `mpt-installer-mac`.
//!
//! Honors `docs/MACOS_POWER_ACCEPTANCE.md`:
//! - Themes set `motion: 0.0` (no decorative transitions on macOS).
//! - Progress bar is hidden at rest (zero idle redraws).
//! - Busy indeterminate state renders a static themed bar (no continuous `request_repaint()` loop).
//! - Background worker progress reports are coalesced through `ProgressSlot` (latest-wins).

use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

use cpui::accesskit::Role;
#[cfg(target_os = "macos")]
use cpui::FontSpec;
use cpui::{
    App, AppControl, Appearance, Edges, Locale, Options, Rect, Sizing, Theme, Ui, Waker, Window,
};

use crate::args::InstallerArgs;
use crate::constants::{WINDOW_HEIGHT, WINDOW_TITLE, WINDOW_WIDTH};
use crate::model::{InstallerController, InstallerEvent, PrimaryAction, ProgressSlot};
use crate::updater::{CliUpdaterRunner, UpdaterConfig, UpdaterRunner};

/// Builds the fixed-size centered CPUI window options matching `InstallerWindow.cs`.
pub fn window_options() -> Options {
    let light = Theme {
        motion: 0.0,
        ..Theme::light()
    };
    let dark = Theme {
        motion: 0.0,
        ..Theme::dark()
    };
    let options = Options::new(WINDOW_TITLE)
        .size(WINDOW_WIDTH, WINDOW_HEIGHT)
        .resizable(false)
        .centered()
        .appearance(Appearance::System)
        .locale(Locale::zh_cn())
        .themes(light, dark);
    #[cfg(target_os = "macos")]
    let options = options.font(FontSpec::Name("PingFang SC".into()));
    options
}

/// Launches the installed `MyPowerTools.app` bundle via `/usr/bin/open` on macOS.
pub fn launch_product(app_bundle: &Path) -> Result<(), String> {
    if app_bundle.as_os_str().is_empty() || !app_bundle.is_dir() {
        return Err("missing".to_owned());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/open")
            .arg(app_bundle)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("仅适用于 macOS。".to_owned())
    }
}

/// CPUI application hosting the macOS online installer and updater UI.
pub struct InstallerApp {
    controller: InstallerController,
    config: UpdaterConfig,
    runner: Arc<dyn UpdaterRunner>,
    tx: Sender<InstallerEvent>,
    rx: Receiver<InstallerEvent>,
    progress_slot: ProgressSlot,
    started: bool,
    should_quit: bool,
}

impl InstallerApp {
    /// Constructs a production installer window backed by `CliUpdaterRunner`.
    pub fn new(args: InstallerArgs) -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf));
        let app_bundle_path = args.resolve_app_bundle_path(exe_dir.as_deref());
        let data_root = args.resolve_data_root();
        let channel = args.resolve_channel().to_owned();
        let mut config = UpdaterConfig::new(app_bundle_path, data_root, channel);
        config.updater_path = args.updater_path;
        config.feed_url = args.feed_url;
        config.force = args.force;
        config.allow_unsigned = args.allow_unsigned;
        config.relaunch = !args.no_relaunch;
        config.exclude_pids = args.exclude_pids;
        let self_pid = std::process::id();
        if !config.exclude_pids.contains(&self_pid) {
            config.exclude_pids.push(self_pid);
        }
        let auto_update = args.auto_update;
        Self::with_runner(
            config,
            auto_update,
            cfg!(target_os = "macos"),
            Arc::new(CliUpdaterRunner),
        )
    }

    /// Constructs an installer app with an injected runner and OS flag (for deterministic tests).
    pub fn with_runner(
        config: UpdaterConfig,
        auto_update: bool,
        is_macos: bool,
        runner: Arc<dyn UpdaterRunner>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            controller: InstallerController::new(auto_update, is_macos),
            config,
            runner,
            tx,
            rx,
            progress_slot: ProgressSlot::new(),
            started: false,
            should_quit: false,
        }
    }

    /// Exposes a read-only view of the current UI state for tests.
    pub fn controller(&self) -> &InstallerController {
        &self.controller
    }

    fn start_check(&mut self, waker: Waker) {
        if !self.controller.is_macos {
            self.controller.set_unsupported_os();
            return;
        }
        self.controller.begin_check();
        let runner = Arc::clone(&self.runner);
        let config = self.config.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = runner.check(&config).map_err(|err| err.to_string());
            let _ = tx.send(InstallerEvent::CheckFinished(result));
            waker.wake();
        });
    }

    fn start_apply(&mut self, waker: Waker) {
        self.controller.begin_apply();
        let runner = Arc::clone(&self.runner);
        let config = self.config.clone();
        let tx = self.tx.clone();
        let progress_slot = self.progress_slot.clone();
        std::thread::spawn(move || {
            let waker_for_progress = waker.clone();
            let result = runner
                .apply(&config, &move |report| {
                    if progress_slot.push(report) {
                        waker_for_progress.wake();
                    }
                })
                .map_err(|err| err.to_string());
            let _ = tx.send(InstallerEvent::ApplyFinished(result));
            waker.wake();
        });
    }

    fn drain_events(&mut self, waker: Waker) {
        if let Some(report) = self.progress_slot.take() {
            self.controller.apply_progress(&report);
        }
        while let Ok(event) = self.rx.try_recv() {
            match event {
                InstallerEvent::CheckFinished(result) => {
                    if self.controller.finish_check(result) {
                        self.start_apply(waker.clone());
                    }
                }
                InstallerEvent::ApplyFinished(result) => {
                    self.controller.finish_apply(result, Instant::now());
                }
                InstallerEvent::Progress(report) => {
                    self.controller.apply_progress(&report);
                }
            }
        }
    }

    fn handle_primary_action(&mut self, waker: Waker) {
        match self.controller.state.action {
            PrimaryAction::Install | PrimaryAction::RetryApply => self.start_apply(waker),
            PrimaryAction::RetryCheck => self.start_check(waker),
            PrimaryAction::Open => match launch_product(&self.config.app_bundle_path) {
                Ok(()) => self.should_quit = true,
                Err(err) if err == "missing" => self.controller.set_open_missing(),
                Err(err) => self.controller.set_open_error(&err),
            },
            PrimaryAction::None => {}
        }
    }
}

impl App for InstallerApp {
    fn update(&mut self, app: &mut AppControl<'_>) {
        if !self.started {
            self.started = true;
            if self.controller.is_macos {
                self.start_check(app.waker());
            }
        }
        self.drain_events(app.waker());
        if self.should_quit || app.windows().is_empty() {
            app.quit();
        }
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        self.controller.try_close()
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        if !self.started {
            self.started = true;
            if self.controller.is_macos {
                self.start_check(ui.waker());
            }
        }
        self.drain_events(ui.waker());

        if let Some(deadline) = self.controller.state.shutdown_deadline {
            let now = Instant::now();
            if now >= deadline {
                self.should_quit = true;
                ui.quit();
            } else {
                ui.request_repaint_after(deadline.saturating_duration_since(now));
            }
        }

        let status = self.controller.state.status.clone();
        let detail = self.controller.state.detail.clone();
        let progress_visible = self.controller.state.progress_visible;
        let progress_indeterminate = self.controller.state.progress_indeterminate;
        let progress_percent = self.controller.state.progress_percent;
        let primary_visible = self.controller.state.primary_visible;
        let primary_enabled = self.controller.state.primary_enabled;
        let primary_label = self.controller.state.primary_label.clone();
        let quit_enabled = self.controller.state.quit_enabled;

        let mut clicked_primary = false;
        let mut clicked_quit = false;

        ui.column()
            .fill()
            .padding(Edges {
                left: 32.0,
                right: 32.0,
                top: 28.0,
                bottom: 24.0,
            })
            .children(|ui| {
                ui.column().w_fill().children(|ui| {
                    ui.text("MyPowerTools").text_size(26).font_semibold();
                    ui.text("安装或更新 MyPowerTools，全程无需使用终端。")
                        .text_size(13)
                        .muted()
                        .mt(4);

                    ui.column().w_fill().min_h(40).mt(28).children(|ui| {
                        ui.text(status).text_size(14).w_fill();
                    });

                    if progress_visible {
                        ui.column().w_fill().mt(10).children(|ui| {
                            if progress_indeterminate {
                                // Static busy bar on macOS: never triggers continuous repaints.
                                ui.canvas(Sizing::FILL, 6)
                                    .pointer_events_none()
                                    .aria_role(Role::ProgressIndicator)
                                    .aria_label("正在处理")
                                    .paint(|p| {
                                        let (w, h) = p.size();
                                        let theme = *p.theme();
                                        p.rounded(
                                            Rect::new(0.0, 0.0, w, h),
                                            h / 2.0,
                                            theme.muted,
                                        );
                                        let seg_w = (w * 0.35).max(h).min(w);
                                        let seg_x = (w - seg_w) / 2.0;
                                        p.rounded(
                                            Rect::new(seg_x, 0.0, seg_w, h),
                                            h / 2.0,
                                            theme.accent,
                                        );
                                    });
                            } else {
                                let fraction = f64::from(progress_percent) / 100.0;
                                ui.progress(Some(fraction)).w_fill();
                            }
                        });
                    }

                    ui.column().w_fill().min_h(16).mt(6).children(|ui| {
                        if !detail.is_empty() {
                            ui.text(detail).text_size(12).muted().w_fill();
                        }
                    });
                });

                ui.spacer();

                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .children(|ui| {
                        clicked_quit = ui
                            .button("退出")
                            .outline()
                            .small()
                            .disabled(!quit_enabled)
                            .clicked();
                        if primary_visible {
                            clicked_primary = ui
                                .button(primary_label)
                                .primary()
                                .w(150)
                                .disabled(!primary_enabled)
                                .clicked();
                        }
                    });
            });

        if clicked_quit {
            ui.request_close();
        }
        if clicked_primary {
            self.handle_primary_action(ui.waker());
        }
        if self.should_quit {
            ui.quit();
        }
    }
}
