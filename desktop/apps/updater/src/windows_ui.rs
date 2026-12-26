use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use cpui::{App, AppControl, Appearance, IconName, Locale, Options, Ui, Waker, Window};

use crate::consent::{
    CloseTarget, ConsentPrompt, ProcessController, SystemProcessController, build_consent_prompt,
    find_unapproved_targets, merge_close_targets,
};
use crate::engine::{
    CheckOutcome, EngineConfig, LocalInstallOptions, OtaEngine, OtaStage, ProgressEvent,
    UpdateOptions, build_health_report, has_dev_overlay_marker,
};
use crate::error::{Result, UpdaterError};
use crate::layout::WINDOWS_RUST_EXECUTABLES;
use crate::transaction::{ExistingInstall, RecoveryReport, detect_existing_install};
use crate::version::{OtaVersion, decide_update};

/// Configuration handed to the CPUI `=0.4.3` Windows installer / upgrader window.
#[derive(Debug, Clone)]
pub struct InstallerUiConfig {
    pub engine_config: EngineConfig,
    pub channel: String,
    pub feed_source: Option<String>,
    pub package_root: Option<PathBuf>,
    pub target_version: Option<String>,
    pub allow_unsigned: bool,
    pub force: bool,
    pub auto_update: bool,
    pub close_targets: Vec<CloseTarget>,
}

/// Additional CLI/runtime flags passed through to the CPUI wizard without breaking
/// callers that construct `InstallerUiConfig` directly.
#[derive(Debug, Clone)]
pub struct InstallerUiOptions {
    pub excluded_pids: Vec<u32>,
    pub public_key_hex: Option<String>,
    pub public_key_path: Option<PathBuf>,
    pub download_base_url: Option<String>,
    pub current_version_override: Option<String>,
    pub keep_backup: bool,
    pub apply_deletes: bool,
    pub skip_full_recovery_on_health_failure: bool,
    pub create_desktop_shortcut: bool,
    pub create_start_menu_shortcut: bool,
    pub enable_autostart: bool,
}

impl Default for InstallerUiOptions {
    fn default() -> Self {
        Self {
            excluded_pids: Vec::new(),
            public_key_hex: None,
            public_key_path: None,
            download_base_url: None,
            current_version_override: None,
            keep_backup: false,
            apply_deletes: true,
            skip_full_recovery_on_health_failure: false,
            create_desktop_shortcut: false,
            create_start_menu_shortcut: true,
            enable_autostart: false,
        }
    }
}

/// Wizard phase displayed in `ui.steps(...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardPhase {
    Checking,
    Consent,
    Applying,
    Succeeded,
    Failed,
    DowngradeBlocked,
}

impl WizardPhase {
    pub fn step_index(self) -> usize {
        match self {
            Self::Checking => 0,
            Self::Consent | Self::DowngradeBlocked => 1,
            Self::Applying => 2,
            Self::Failed => 3,
            // Past the last step so every step renders as completed.
            Self::Succeeded => 4,
        }
    }
}

/// Pure-Rust view state for the Windows install/upgrade CPUI window.
/// Kept independent from the OS window loop so unit tests can deterministically
/// verify consent gating, downgrade blocking, legacy migration notices, progress
/// transitions, and rollback/recovery states.
#[derive(Debug, Clone)]
pub struct InstallerViewState {
    pub phase: WizardPhase,
    pub channel: String,
    pub install_dir: String,
    pub data_root: String,
    pub current_version: Option<String>,
    pub target_version: Option<String>,
    pub existing_install: ExistingInstall,
    pub consent_prompt: ConsentPrompt,
    pub consent_granted: bool,
    pub retain_data: bool,
    pub create_desktop_shortcut: bool,
    pub create_start_menu_shortcut: bool,
    pub enable_autostart: bool,
    pub status_message: String,
    pub error_message: Option<String>,
    pub rolled_back: bool,
    pub progress_fraction: Option<f64>,
    pub progress_detail: String,
    pub active_stage: Option<OtaStage>,
    pub logs: Vec<String>,
}

impl InstallerViewState {
    pub fn new(config: &InstallerUiConfig) -> Self {
        let prompt = build_consent_prompt(false, config.close_targets.clone(), false);
        Self {
            phase: WizardPhase::Checking,
            channel: config.channel.clone(),
            install_dir: config.engine_config.install_root.display().to_string(),
            data_root: config.engine_config.data_root.display().to_string(),
            current_version: None,
            target_version: config.target_version.clone(),
            existing_install: ExistingInstall::Fresh,
            consent_prompt: prompt,
            consent_granted: false,
            retain_data: true,
            create_desktop_shortcut: false,
            create_start_menu_shortcut: true,
            enable_autostart: false,
            status_message: "正在检查当前安装与更新信息…".to_owned(),
            error_message: None,
            rolled_back: false,
            progress_fraction: None,
            progress_detail: String::new(),
            active_stage: Some(OtaStage::Check),
            logs: Vec::new(),
        }
    }

    /// Returns whether the primary Install/Upgrade button is enabled.
    pub fn can_start_apply(&self) -> bool {
        self.phase == WizardPhase::Consent && self.consent_granted && self.retain_data
    }

    pub fn push_log(&mut self, line: impl Into<String>) {
        const MAX_LOGS: usize = 200;
        if self.logs.len() >= MAX_LOGS {
            let drain = self.logs.len() + 1 - MAX_LOGS;
            self.logs.drain(0..drain);
        }
        self.logs.push(line.into());
    }

    pub fn apply_detected_targets(
        &mut self,
        has_dev_overlay: bool,
        detected_targets: Vec<CloseTarget>,
        include_current_shell: bool,
    ) {
        let merged = merge_close_targets(self.consent_prompt.targets.clone(), detected_targets);
        self.consent_prompt = build_consent_prompt(has_dev_overlay, merged, include_current_shell);
    }

    pub fn apply_check_outcome(&mut self, outcome: &CheckOutcome) {
        self.existing_install = outcome.existing_install.clone();
        self.current_version = Some(outcome.report.current_version.clone());
        self.target_version = Some(outcome.report.latest_version.clone());
        self.consent_prompt = build_consent_prompt(
            outcome.has_dev_overlay,
            self.consent_prompt.targets.clone(),
            outcome.existing_install.is_installed(),
        );
        self.consent_granted = false;
        self.error_message = None;
        self.rolled_back = false;
        self.progress_fraction = None;
        self.progress_detail.clear();
        self.active_stage = Some(OtaStage::Check);

        if outcome.report.reason == "downgrade-blocked" {
            self.phase = WizardPhase::DowngradeBlocked;
            self.status_message = format!(
                "已阻止降级：当前版本 {} 高于目标版本 {}。",
                outcome.report.current_version, outcome.report.latest_version
            );
        } else if !outcome.report.available {
            self.phase = WizardPhase::Succeeded;
            self.status_message = format!("当前已是最新版本 {}。", outcome.report.current_version);
            self.progress_fraction = Some(1.0);
            self.active_stage = Some(OtaStage::Done);
        } else {
            self.phase = WizardPhase::Consent;
            self.status_message = if outcome.existing_install.is_legacy_dotnet() {
                format!(
                    "检测到旧版 .NET 安装，确认后将备份旧版本并升级至 Rust 原生版 {}（保留全部数据）。",
                    outcome.report.latest_version
                )
            } else if outcome.existing_install.is_installed() {
                format!(
                    "发现新版本 {}（当前 {}），请确认关闭占用进程后开始升级。",
                    outcome.report.latest_version, outcome.report.current_version
                )
            } else {
                format!("准备安装 MyPowerTools {}。", outcome.report.latest_version)
            };
        }
    }

    pub fn apply_local_ready(
        &mut self,
        existing: ExistingInstall,
        target_version: String,
        has_dev_overlay: bool,
        detected_targets: Vec<CloseTarget>,
        force: bool,
    ) {
        let current_str = existing.version().unwrap_or("0.0.0").to_owned();
        let current_ver = current_str.parse::<OtaVersion>().unwrap_or(OtaVersion::ZERO);
        let parsed_target = target_version.parse::<OtaVersion>();

        self.existing_install = existing.clone();
        self.current_version = Some(current_str.clone());
        self.target_version = Some(target_version.clone());
        self.consent_prompt = build_consent_prompt(
            has_dev_overlay,
            detected_targets,
            existing.is_installed(),
        );
        self.consent_granted = false;
        self.error_message = None;
        self.rolled_back = false;
        self.progress_fraction = None;
        self.progress_detail.clear();
        self.active_stage = Some(OtaStage::Check);

        match parsed_target {
            Err(err) => self.apply_failure(err.to_string(), false),
            Ok(target_ver) => {
                let decision = decide_update(existing.is_installed(), current_ver, target_ver, force);
                if decision.reason == "downgrade-blocked" {
                    self.phase = WizardPhase::DowngradeBlocked;
                    self.status_message = format!(
                        "已阻止降级：当前版本 {current_str} 高于目标版本 {target_version}。"
                    );
                } else {
                    self.phase = WizardPhase::Consent;
                    self.status_message = if existing.is_legacy_dotnet() {
                        format!(
                            "检测到旧版 .NET 安装（{current_str}），确认后将备份并迁移至 Rust 原生版 {target_version}。"
                        )
                    } else if existing.is_installed() {
                        format!(
                            "准备从本地包升级 MyPowerTools（{current_str} → {target_version}），请确认关闭占用进程。"
                        )
                    } else {
                        format!("准备从本地包安装 MyPowerTools {target_version}。")
                    };
                }
            }
        }
    }

    pub fn invalidate_consent(
        &mut self,
        targets: Vec<CloseTarget>,
        has_dev_overlay: bool,
        message: String,
    ) {
        self.phase = WizardPhase::Consent;
        self.consent_granted = false;
        self.progress_fraction = None;
        self.progress_detail.clear();
        self.active_stage = Some(OtaStage::Check);
        self.consent_prompt =
            build_consent_prompt(has_dev_overlay, targets, self.existing_install.is_installed());
        self.status_message = message.clone();
        self.push_log(format!("[consent] {message}"));
    }

    pub fn apply_progress(&mut self, event: &ProgressEvent) {
        self.active_stage = Some(event.stage);
        self.status_message = event.message.clone();
        if let Some(pct) = event.percent {
            self.progress_fraction = Some((f64::from(pct) / 100.0).clamp(0.0, 1.0));
            if let Some(received) = event.received_bytes {
                self.progress_detail =
                    format!("{pct}% · {}", format_progress_bytes(received, event.total_bytes));
            } else {
                self.progress_detail = format!("{pct}%");
            }
        } else if event.stage == OtaStage::Done {
            self.progress_fraction = Some(1.0);
            self.progress_detail = "100%".to_owned();
        } else if event.stage == OtaStage::Download {
            self.progress_fraction = None;
            self.progress_detail = event
                .received_bytes
                .map(|r| format_progress_bytes(r, event.total_bytes))
                .unwrap_or_default();
        } else {
            // Switch back to indeterminate sweep for verify/stage/stop/swap/health after downloads.
            self.progress_fraction = None;
            self.progress_detail.clear();
        }
        self.push_log(event.to_stderr_line());
    }

    pub fn apply_success(&mut self, version: String, legacy_backup: Option<String>) {
        self.phase = WizardPhase::Succeeded;
        self.target_version = Some(version.clone());
        self.progress_fraction = Some(1.0);
        self.progress_detail = "100%".to_owned();
        self.active_stage = Some(OtaStage::Done);
        self.error_message = None;
        self.rolled_back = false;
        self.status_message = match legacy_backup {
            Some(backup) => format!("升级至 {version} 完成。旧版安装已备份至：{backup}"),
            None => format!("MyPowerTools {version} 已成功就绪，用户数据已完整保留。"),
        };
        self.push_log(self.status_message.clone());
    }

    pub fn apply_recovery_report(&mut self, report: &RecoveryReport) {
        self.phase = WizardPhase::Succeeded;
        self.progress_fraction = Some(1.0);
        self.progress_detail = "100%".to_owned();
        self.active_stage = Some(OtaStage::Done);
        self.error_message = None;
        self.rolled_back = !report.restored_transactions.is_empty();
        let preserved_note = if report.preserved_failed_rollbacks.is_empty() {
            String::new()
        } else {
            format!(
                " 保留需人工检查的失败回滚目录：{}。",
                report.preserved_failed_rollbacks.join("、")
            )
        };
        self.status_message = format!(
            "恢复完成：还原 {} 个事务，清理 {} 个暂存目录。{preserved_note}",
            report.restored_transactions.len(),
            report.cleaned_staging_dirs.len()
        );
        self.push_log(self.status_message.clone());
    }

    pub fn apply_failure(&mut self, message: String, rolled_back: bool) {
        self.phase = WizardPhase::Failed;
        self.error_message = Some(message.clone());
        self.rolled_back = rolled_back;
        self.progress_fraction = None;
        self.progress_detail.clear();
        self.active_stage = if rolled_back {
            Some(OtaStage::Rollback)
        } else {
            None
        };
        self.status_message = if rolled_back {
            "更新未完成，已自动回滚到原有安装。".to_owned()
        } else {
            "更新失败，请查看错误详情和恢复路径。".to_owned()
        };
        self.push_log(format!("ERROR: {message}"));
    }
}

pub fn format_progress_bytes(received: u64, total: Option<u64>) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let fmt = |bytes: u64| -> String {
        if (bytes as f64) >= MB {
            format!("{:.1} MB", bytes as f64 / MB)
        } else {
            format!("{:.0} KB", (bytes as f64 / 1024.0).ceil())
        }
    };
    match total.filter(|&t| t > 0) {
        Some(t) => format!("{} / {}", fmt(received), fmt(t)),
        None => fmt(received),
    }
}

enum WorkerEvent {
    CheckReady {
        outcome: Box<CheckOutcome>,
        detected_targets: Vec<CloseTarget>,
    },
    LocalReady {
        existing: ExistingInstall,
        target_version: String,
        has_dev_overlay: bool,
        detected_targets: Vec<CloseTarget>,
    },
    ConsentInvalidated {
        targets: Vec<CloseTarget>,
        has_dev_overlay: bool,
        message: String,
    },
    Progress(ProgressEvent),
    Done {
        version: String,
        legacy_backup: Option<String>,
    },
    Recovered(RecoveryReport),
    Failed {
        message: String,
        rolled_back: bool,
    },
}

/// CPUI `=0.4.3` application implementing the Windows installer/upgrader interface.
pub struct InstallerApp {
    config: InstallerUiConfig,
    options: InstallerUiOptions,
    controller: Arc<dyn ProcessController>,
    state: InstallerViewState,
    receiver: Option<Receiver<WorkerEvent>>,
    started_initial_check: bool,
    pending_recheck: bool,
    pending_apply: bool,
    pending_recover: bool,
}

impl InstallerApp {
    pub fn new(config: InstallerUiConfig) -> Self {
        Self::with_options(
            config,
            InstallerUiOptions::default(),
            Arc::new(SystemProcessController),
        )
    }

    pub fn with_options(
        config: InstallerUiConfig,
        options: InstallerUiOptions,
        controller: Arc<dyn ProcessController>,
    ) -> Self {
        let mut state = InstallerViewState::new(&config);
        state.create_desktop_shortcut = options.create_desktop_shortcut;
        state.create_start_menu_shortcut = options.create_start_menu_shortcut;
        state.enable_autostart = options.enable_autostart;
        Self {
            config,
            options,
            controller,
            state,
            receiver: None,
            started_initial_check: false,
            pending_recheck: false,
            pending_apply: false,
            pending_recover: false,
        }
    }

    fn drain_events(&mut self) {
        let mut disconnected = false;
        if let Some(rx) = &self.receiver {
            loop {
                match rx.try_recv() {
                    Ok(WorkerEvent::CheckReady {
                        outcome,
                        detected_targets,
                    }) => {
                        let targets = merge_close_targets(
                            self.config.close_targets.clone(),
                            detected_targets,
                        );
                        self.state.consent_prompt.targets = targets;
                        self.state.apply_check_outcome(&outcome);
                    }
                    Ok(WorkerEvent::LocalReady {
                        existing,
                        target_version,
                        has_dev_overlay,
                        detected_targets,
                    }) => {
                        let targets = merge_close_targets(
                            self.config.close_targets.clone(),
                            detected_targets,
                        );
                        self.state.apply_local_ready(
                            existing,
                            target_version,
                            has_dev_overlay,
                            targets,
                            self.config.force,
                        );
                    }
                    Ok(WorkerEvent::ConsentInvalidated {
                        targets,
                        has_dev_overlay,
                        message,
                    }) => {
                        self.state
                            .invalidate_consent(targets, has_dev_overlay, message);
                    }
                    Ok(WorkerEvent::Progress(ev)) => self.state.apply_progress(&ev),
                    Ok(WorkerEvent::Done {
                        version,
                        legacy_backup,
                    }) => self.state.apply_success(version, legacy_backup),
                    Ok(WorkerEvent::Recovered(report)) => {
                        self.state.apply_recovery_report(&report);
                    }
                    Ok(WorkerEvent::Failed {
                        message,
                        rolled_back,
                    }) => self.state.apply_failure(message, rolled_back),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.receiver = None;
        }
    }

    fn spawn_check(&mut self, waker: Waker) {
        if self.receiver.is_some() {
            return;
        }
        self.state.phase = WizardPhase::Checking;
        self.state.consent_granted = false;
        self.state.error_message = None;
        self.state.rolled_back = false;
        self.state.progress_fraction = None;
        self.state.progress_detail.clear();
        self.state.active_stage = Some(OtaStage::Check);
        self.state.status_message = "正在检查当前安装、占用进程与更新源…".to_owned();

        let cfg = self.config.clone();
        let runtime_opts = self.options.clone();
        let controller = Arc::clone(&self.controller);
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);

        thread::spawn(move || {
            let detected_targets =
                controller.scan(&cfg.engine_config.install_root, &runtime_opts.excluded_pids);
            let engine = OtaEngine::offline(cfg.engine_config.clone());
            if let Some(pkg_root) = cfg.package_root {
                let version = cfg.target_version.unwrap_or_else(|| "0.1.0".to_owned());
                if !pkg_root.is_dir() {
                    let _ = tx.send(WorkerEvent::Failed {
                        message: format!("本地安装包目录不存在：{}", pkg_root.display()),
                        rolled_back: false,
                    });
                    waker.wake();
                    return;
                }
                let health = build_health_report(
                    &pkg_root,
                    &version,
                    WINDOWS_RUST_EXECUTABLES,
                    None,
                );
                match health {
                    Ok(report) if !report.ok => {
                        let missing: Vec<&str> = report
                            .checks
                            .iter()
                            .filter(|c| !c.ok)
                            .map(|c| c.path.as_str())
                            .collect();
                        let _ = tx.send(WorkerEvent::Failed {
                            message: format!(
                                "本地安装包缺少必需的可执行文件：{}",
                                missing.join("、")
                            ),
                            rolled_back: false,
                        });
                    }
                    Err(err) => {
                        let _ = tx.send(WorkerEvent::Failed {
                            message: err.to_string(),
                            rolled_back: false,
                        });
                    }
                    Ok(_) => {
                        let existing = detect_existing_install(
                            &cfg.engine_config.install_root,
                            &cfg.engine_config.state_root,
                            WINDOWS_RUST_EXECUTABLES,
                        );
                        let has_dev = has_dev_overlay_marker(&cfg.engine_config.install_root);
                        let _ = tx.send(WorkerEvent::LocalReady {
                            existing,
                            target_version: version,
                            has_dev_overlay: has_dev,
                            detected_targets,
                        });
                    }
                }
                waker.wake();
                return;
            }

            let opts = UpdateOptions {
                channel: Some(cfg.channel),
                feed_source: cfg.feed_source,
                download_base_url: runtime_opts.download_base_url,
                public_key_hex: runtime_opts.public_key_hex,
                public_key_path: runtime_opts.public_key_path,
                current_version_override: runtime_opts.current_version_override,
                allow_unsigned: cfg.allow_unsigned,
                force: cfg.force,
                ..UpdateOptions::default()
            };
            let mut report = |ev: ProgressEvent| {
                let _ = tx.send(WorkerEvent::Progress(ev));
                waker.wake();
            };
            match engine.check(&opts, &mut report) {
                Ok(outcome) => {
                    let _ = tx.send(WorkerEvent::CheckReady {
                        outcome: Box::new(outcome),
                        detected_targets,
                    });
                }
                Err(err) => {
                    let _ = tx.send(WorkerEvent::Failed {
                        message: err.to_string(),
                        rolled_back: false,
                    });
                }
            }
            waker.wake();
        });
    }

    fn spawn_apply(&mut self, waker: Waker) {
        if self.receiver.is_some() || !self.state.can_start_apply() {
            return;
        }
        let approved_targets = self.state.consent_prompt.targets.clone();
        self.state.phase = WizardPhase::Applying;
        self.state.error_message = None;
        self.state.rolled_back = false;
        self.state.progress_fraction = None;
        self.state.progress_detail.clear();
        self.state.active_stage = Some(OtaStage::Stop);
        self.state.status_message = "正在核对进程授权并安全应用更新…".to_owned();

        let cfg = self.config.clone();
        let runtime_opts = self.options.clone();
        let controller = Arc::clone(&self.controller);
        let desktop_shortcut = self.state.create_desktop_shortcut;
        let start_menu_shortcut = self.state.create_start_menu_shortcut;
        let enable_autostart = self.state.enable_autostart;
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);

        thread::spawn(move || {
            let live_now =
                controller.scan(&cfg.engine_config.install_root, &runtime_opts.excluded_pids);
            let unapproved = find_unapproved_targets(&approved_targets, &live_now);
            if !unapproved.is_empty() {
                let names: Vec<&str> = unapproved
                    .iter()
                    .map(|t| t.display_name.as_str())
                    .collect();
                let merged = merge_close_targets(approved_targets, live_now);
                let _ = tx.send(WorkerEvent::ConsentInvalidated {
                    targets: merged,
                    has_dev_overlay: has_dev_overlay_marker(&cfg.engine_config.install_root),
                    message: format!(
                        "检测到新的占用进程（{}），请重新确认关闭授权后再开始更新。",
                        names.join("、")
                    ),
                });
                waker.wake();
                return;
            }

            let engine = OtaEngine::offline(cfg.engine_config.clone());
            let mut report = |ev: ProgressEvent| {
                let _ = tx.send(WorkerEvent::Progress(ev));
                waker.wake();
            };

            if let Some(pkg_root) = cfg.package_root {
                let version = cfg.target_version.unwrap_or_else(|| "0.1.0".to_owned());
                let opts = LocalInstallOptions {
                    package_root: pkg_root,
                    version,
                    channel: cfg.channel,
                    force: cfg.force,
                    dry_run: false,
                    keep_backup: runtime_opts.keep_backup,
                    create_desktop_shortcut: desktop_shortcut,
                    create_start_menu_shortcut: start_menu_shortcut,
                    enable_autostart,
                    explicit_yes: true,
                    is_interactive: false,
                };
                match engine.install_local_package_with_controller(
                    &opts,
                    &approved_targets,
                    &runtime_opts.excluded_pids,
                    controller.as_ref(),
                    || Ok("n".to_owned()),
                    &mut report,
                ) {
                    Ok(done) => {
                        let _ = tx.send(WorkerEvent::Done {
                            version: done.version,
                            legacy_backup: done.legacy_backup_dir,
                        });
                    }
                    Err(err) => {
                        let rolled_back = matches!(err, UpdaterError::RolledBack(_));
                        let _ = tx.send(WorkerEvent::Failed {
                            message: err.to_string(),
                            rolled_back,
                        });
                    }
                }
            } else {
                let opts = UpdateOptions {
                    channel: Some(cfg.channel),
                    feed_source: cfg.feed_source,
                    download_base_url: runtime_opts.download_base_url,
                    public_key_hex: runtime_opts.public_key_hex,
                    public_key_path: runtime_opts.public_key_path,
                    current_version_override: runtime_opts.current_version_override,
                    allow_unsigned: cfg.allow_unsigned,
                    force: cfg.force,
                    explicit_yes: true,
                    is_interactive: false,
                    apply_deletes: runtime_opts.apply_deletes,
                    keep_backup: runtime_opts.keep_backup,
                    skip_full_recovery_on_health_failure: runtime_opts
                        .skip_full_recovery_on_health_failure,
                };
                match engine.apply_with_controller(
                    &opts,
                    approved_targets,
                    &runtime_opts.excluded_pids,
                    controller.as_ref(),
                    || Ok("n".to_owned()),
                    &mut report,
                ) {
                    Ok(done) => {
                        let _ = tx.send(WorkerEvent::Done {
                            version: done.to_version.unwrap_or_default(),
                            legacy_backup: done.legacy_backup_dir,
                        });
                    }
                    Err(err) => {
                        let rolled_back = matches!(err, UpdaterError::RolledBack(_));
                        let _ = tx.send(WorkerEvent::Failed {
                            message: err.to_string(),
                            rolled_back,
                        });
                    }
                }
            }
            waker.wake();
        });
    }

    fn spawn_recover(&mut self, waker: Waker) {
        if self.receiver.is_some() {
            return;
        }
        self.state.phase = WizardPhase::Applying;
        self.state.progress_fraction = None;
        self.state.progress_detail.clear();
        self.state.active_stage = Some(OtaStage::Rollback);
        self.state.status_message = "正在检查并恢复未完成的备份事务…".to_owned();
        let cfg = self.config.clone();
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);

        thread::spawn(move || {
            let engine = OtaEngine::offline(cfg.engine_config);
            match engine.recover() {
                Ok(report) => {
                    let _ = tx.send(WorkerEvent::Recovered(report));
                }
                Err(err) => {
                    let _ = tx.send(WorkerEvent::Failed {
                        message: err.to_string(),
                        rolled_back: false,
                    });
                }
            }
            waker.wake();
        });
    }
}

impl App for InstallerApp {
    fn update(&mut self, app: &mut AppControl<'_>) {
        self.drain_events();
        let waker = app.waker();
        if !self.started_initial_check {
            self.started_initial_check = true;
            self.spawn_check(waker.clone());
        }
        if self.pending_recheck {
            self.pending_recheck = false;
            self.spawn_check(waker.clone());
        }
        if self.pending_apply {
            self.pending_apply = false;
            self.spawn_apply(waker.clone());
        }
        if self.pending_recover {
            self.pending_recover = false;
            self.spawn_recover(waker);
        }
        if app.windows().is_empty() {
            app.quit();
        }
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        // Guard against closing mid-swap while files are moving.
        self.state.phase != WizardPhase::Applying
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.drain_events();
        let t = ui.theme();
        let phase = self.state.phase;
        let busy = matches!(phase, WizardPhase::Checking | WizardPhase::Applying);

        ui.column().fill().p(24).gap(t.spacing * 2.0).children(|ui| {
            // Header
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.column().gap(4).children(|ui| {
                    ui.title("MyPowerTools 安装与更新");
                    let mode_label = if self.config.auto_update {
                        "应用内更新（需显式确认）"
                    } else {
                        "独立安装与更新"
                    };
                    ui.text(format_args!(
                        "通道：{}  ·  {}  ·  原生 Rust 运行时（无需 .NET）",
                        self.state.channel, mode_label
                    ))
                    .text_sm()
                    .muted();
                });
                match phase {
                    WizardPhase::Succeeded => {
                        ui.badge("已完成").success().icon(IconName::Success);
                    }
                    WizardPhase::Failed => {
                        ui.badge(if self.state.rolled_back { "已回滚" } else { "失败" })
                            .danger()
                            .icon(IconName::Error);
                    }
                    WizardPhase::DowngradeBlocked => {
                        ui.badge("已阻止降级").warning().icon(IconName::Warning);
                    }
                    WizardPhase::Applying => {
                        ui.badge("处理中").primary();
                    }
                    WizardPhase::Checking => {
                        ui.badge("检查中").primary();
                    }
                    WizardPhase::Consent => {
                        ui.badge("等待确认").warning();
                    }
                }
            });

            // Stepper
            ui.steps(phase.step_index()).children(|steps| {
                steps.item("检查").description("检测版本与签名");
                steps.item("确认").description("同意关闭进程");
                steps.item("应用").description("安全备份与替换");
                steps
                    .item("完成")
                    .description("健康检查结果")
                    .failed(phase == WizardPhase::Failed);
            });

            // Body card
            ui.card().w_fill().gap(t.spacing * 1.5).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::Folder).text_color(t.muted_foreground);
                    ui.text(format_args!("安装目录：{}", self.state.install_dir))
                        .text_sm()
                        .mono()
                        .truncate()
                        .w_fill();
                });
                ui.text(format_args!("数据目录（默认保留）：{}", self.state.data_root))
                    .text_sm()
                    .muted()
                    .mono()
                    .truncate()
                    .w_fill();

                if let (Some(cur), Some(tgt)) = (
                    self.state.current_version.as_deref(),
                    self.state.target_version.as_deref(),
                ) {
                    ui.text(format_args!("版本变更：{cur} → {tgt}"))
                        .font_medium()
                        .tabular_nums(true);
                }

                ui.separator();

                match phase {
                    WizardPhase::Checking => {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.spinner();
                            ui.text(&self.state.status_message);
                        });
                    }
                    WizardPhase::Consent => {
                        if self.state.existing_install.is_legacy_dotnet() {
                            ui.alert("检测到旧版 .NET 安装。升级前将自动备份旧安装目录，并完整保留现有设置与用户数据。")
                                .title("旧版迁移")
                                .warning();
                        }
                        if self.state.consent_prompt.has_targets() {
                            ui.text(&self.state.consent_prompt.title).font_semibold();
                            ui.text(&self.state.consent_prompt.intro).text_sm();
                            ui.scroll()
                                .w_fill()
                                .max_h(100)
                                .p(8)
                                .bg_muted()
                                .rounded_md()
                                .gap(2)
                                .children(|ui| {
                                    for target in &self.state.consent_prompt.targets {
                                        ui.text(format_args!("· {}", target.display_name))
                                            .text_sm();
                                    }
                                });
                        } else {
                            ui.text(&self.state.consent_prompt.intro).text_sm().muted();
                        }
                        if !self.state.consent_prompt.footnote.is_empty() {
                            ui.text(&self.state.consent_prompt.footnote)
                                .text_sm()
                                .text_color(t.warning);
                        }

                        ui.checkbox(&mut self.state.retain_data, "保留全部用户数据与配置文件")
                            .disabled(true);
                        if self.config.package_root.is_some() {
                            ui.checkbox(
                                &mut self.state.create_desktop_shortcut,
                                "创建桌面快捷方式",
                            );
                            ui.checkbox(
                                &mut self.state.enable_autostart,
                                "登录后自动启动后台服务",
                            );
                        }
                        ui.checkbox(
                            &mut self.state.consent_granted,
                            "我已了解上述变更，同意关闭占用进程并开始安装/升级",
                        );
                    }
                    WizardPhase::Applying => {
                        ui.row().w_fill().justify_between().items_center().children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.spinner();
                                ui.text(&self.state.status_message).font_medium();
                            });
                            if !self.state.progress_detail.is_empty() {
                                ui.text(&self.state.progress_detail)
                                    .text_sm()
                                    .muted()
                                    .tabular_nums(true);
                            }
                        });
                        ui.progress(self.state.progress_fraction).w_fill();
                    }
                    WizardPhase::DowngradeBlocked => {
                        ui.alert(&self.state.status_message)
                            .title("出于安全考虑已阻止降级")
                            .warning();
                    }
                    WizardPhase::Succeeded => {
                        ui.alert(&self.state.status_message)
                            .title("操作完成")
                            .success();
                        ui.progress(1.0).w_fill();
                    }
                    WizardPhase::Failed => {
                        let detail = self
                            .state
                            .error_message
                            .as_deref()
                            .unwrap_or("未知错误");
                        let title = if self.state.rolled_back {
                            "安装失败，已安全回滚"
                        } else {
                            "安装/更新失败"
                        };
                        ui.alert(detail).title(title).danger();
                        ui.text(detail).text_sm().muted().mono().selectable();
                    }
                }
            });

            // Scrollable progress log
            if !self.state.logs.is_empty() {
                ui.scroll()
                    .w_fill()
                    .h(120)
                    .p(8)
                    .bg_muted()
                    .bordered()
                    .rounded_md()
                    .stick_to_end()
                    .gap(2)
                    .children(|ui| {
                        for line in &self.state.logs {
                            ui.text(line).text_sm().muted().mono();
                        }
                    });
            }

            ui.spacer();

            // Footer action buttons
            ui.row().w_fill().justify_end().gap(t.spacing).children(|ui| {
                if matches!(
                    phase,
                    WizardPhase::Consent | WizardPhase::DowngradeBlocked | WizardPhase::Failed
                ) && ui
                    .button("重新检查")
                    .outline()
                    .icon(IconName::Refresh)
                    .disabled(busy)
                    .clicked()
                {
                    self.pending_recheck = true;
                    ui.waker().wake();
                }

                if phase == WizardPhase::Failed {
                    let recover_clicked = ui
                        .button("尝试恢复旧安装")
                        .outline()
                        .icon(IconName::Refresh)
                        .disabled(busy)
                        .clicked();
                    if recover_clicked {
                        self.pending_recover = true;
                        ui.waker().wake();
                    }
                }

                if phase == WizardPhase::Consent {
                    let confirm_text = self.state.consent_prompt.confirm_label.clone();
                    let can_start = self.state.can_start_apply();
                    let clicked = ui
                        .button(confirm_text)
                        .primary()
                        .icon(IconName::Check)
                        .disabled(!can_start)
                        .clicked();
                    if clicked {
                        self.pending_apply = true;
                        ui.waker().wake();
                    }
                }

                let close_label = if matches!(phase, WizardPhase::Succeeded) {
                    "完成"
                } else {
                    "取消"
                };
                if ui
                    .button(close_label)
                    .outline()
                    .icon(IconName::Close)
                    .disabled(busy)
                    .clicked()
                {
                    ui.quit();
                }
            });
        });
    }
}

/// Launches the native CPUI `=0.4.3` Windows installer / upgrader window with default options.
pub fn run_windows_ui(config: InstallerUiConfig) -> Result<()> {
    run_windows_ui_with_options(config, InstallerUiOptions::default())
}

/// Launches the native CPUI `=0.4.3` Windows installer / upgrader window with full CLI options.
pub fn run_windows_ui_with_options(
    config: InstallerUiConfig,
    runtime_options: InstallerUiOptions,
) -> Result<()> {
    let options = Options::new("MyPowerTools 安装与更新")
        .size(680, 560)
        .min_size(580, 480)
        .centered()
        .appearance(Appearance::System)
        .locale(Locale::zh_cn())
        .app_id("MyPowerTools.Updater");
    let app = InstallerApp::with_options(
        config,
        runtime_options,
        Arc::new(SystemProcessController),
    );
    cpui::run(options, app).map_err(|err| UpdaterError::Ui(err.to_string()))
}
