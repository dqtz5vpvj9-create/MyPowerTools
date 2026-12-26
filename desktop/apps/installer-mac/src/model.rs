//! Platform-independent installer UI state machine matching `InstallerWindow.cs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::constants::AUTO_CLOSE_DELAY_SECS;
use crate::updater::{ApplyResult, CheckResult, ProgressReport};

/// Primary button action shown at the bottom-right of the installer window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrimaryAction {
    #[default]
    None,
    Install,
    Open,
    RetryCheck,
    RetryApply,
}

/// Event delivered from a background check/apply task back to the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallerEvent {
    CheckFinished(Result<CheckResult, String>),
    ApplyFinished(Result<ApplyResult, String>),
    Progress(ProgressReport),
}

/// Latest-wins progress slot matching `Volatile.Write` / `Interlocked.Exchange` coalescing
/// in the legacy `InstallerWindow.cs`.
#[derive(Debug, Clone, Default)]
pub struct ProgressSlot {
    latest: Arc<Mutex<Option<ProgressReport>>>,
    scheduled: Arc<AtomicBool>,
}

impl ProgressSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores `report` and returns `true` only when the caller should wake the UI thread.
    pub fn push(&self, report: ProgressReport) -> bool {
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some(report);
        }
        !self.scheduled.swap(true, Ordering::AcqRel)
    }

    /// Drains the newest report and resets the wakeup latch.
    pub fn take(&self) -> Option<ProgressReport> {
        self.scheduled.store(false, Ordering::Release);
        self.latest.lock().ok().and_then(|mut guard| guard.take())
    }
}

/// Pure visual state of the macOS installer window.
#[derive(Debug, Clone, PartialEq)]
pub struct InstallerState {
    pub status: String,
    pub detail: String,
    pub progress_visible: bool,
    pub progress_indeterminate: bool,
    pub progress_percent: u8,
    pub action: PrimaryAction,
    pub primary_label: String,
    pub primary_enabled: bool,
    pub primary_visible: bool,
    pub quit_enabled: bool,
    pub busy: bool,
    pub completed: bool,
    pub shutdown_deadline: Option<Instant>,
}

impl Default for InstallerState {
    fn default() -> Self {
        Self {
            status: "正在检查最新版本…".to_owned(),
            detail: String::new(),
            progress_visible: true,
            progress_indeterminate: true,
            progress_percent: 0,
            action: PrimaryAction::None,
            primary_label: "请稍候".to_owned(),
            primary_enabled: false,
            primary_visible: true,
            quit_enabled: false,
            busy: true,
            completed: false,
            shutdown_deadline: None,
        }
    }
}

/// Platform-independent controller driving `InstallerState` transitions.
#[derive(Debug, Clone)]
pub struct InstallerController {
    pub state: InstallerState,
    pub auto_update: bool,
    pub is_macos: bool,
}

impl InstallerController {
    pub fn new(auto_update: bool, is_macos: bool) -> Self {
        let mut controller = Self {
            state: InstallerState::default(),
            auto_update,
            is_macos,
        };
        if !is_macos {
            controller.set_unsupported_os();
        }
        controller
    }

    /// Displays the non-macOS notice and disables installation actions.
    pub fn set_unsupported_os(&mut self) {
        self.set_idle_state("此安装器仅适用于 macOS，请在 Mac 上打开。", PrimaryAction::None, None);
    }

    /// Displays an unrecoverable startup error before checks can run.
    pub fn set_startup_error(&mut self, message: &str) {
        self.set_idle_state(&format!("无法启动安装器：{message}"), PrimaryAction::None, None);
    }

    /// Transitions into the checking state.
    pub fn begin_check(&mut self) {
        self.set_busy("正在检查最新版本…");
    }

    /// Handles a completed update check. Returns `true` when `auto_update` should immediately
    /// start applying an available update.
    pub fn finish_check(&mut self, result: Result<CheckResult, String>) -> bool {
        let check = match result {
            Ok(check) => check,
            Err(err) => {
                self.set_idle_state(
                    &format!("检查更新失败：{err}\n请确认网络连接后重试。"),
                    PrimaryAction::RetryCheck,
                    Some("重试"),
                );
                return false;
            }
        };

        let current = non_empty(check.current_version.as_deref());
        let latest = non_empty(check.latest_version.as_deref());
        let reason = non_empty(check.reason.as_deref());

        if !check.installed {
            let message = match latest {
                Some(ver) => format!("这台 Mac 还没有安装 MyPowerTools。最新版本 {ver}。"),
                None => "这台 Mac 还没有安装 MyPowerTools。".to_owned(),
            };
            self.set_idle_state(&message, PrimaryAction::Install, Some("安装 MyPowerTools"));
            return false;
        }

        if check.available {
            let from = match current {
                Some(ver) => format!("当前版本 {ver}，"),
                None => String::new(),
            };
            let target = latest.unwrap_or("最新版本");
            let label = match latest {
                Some(ver) => format!("更新到 {ver}"),
                None => "更新 MyPowerTools".to_owned(),
            };
            self.set_idle_state(
                &format!("{from}有新版本 {target} 可以更新。"),
                PrimaryAction::Install,
                Some(&label),
            );
            return self.auto_update;
        }

        if reason == Some("downgrade-blocked") {
            let message = format!(
                "已安装 {}，比线上版本 {} 更新，无需更新。",
                current.unwrap_or(""),
                latest.unwrap_or("")
            );
            self.set_idle_state(&message, PrimaryAction::Open, Some("打开 MyPowerTools"));
            return false;
        }

        let message = format!("已是最新版本 {}", current.or(latest).unwrap_or(""));
        self.set_idle_state(&message, PrimaryAction::Open, Some("打开 MyPowerTools"));
        false
    }

    /// Transitions into the applying state.
    pub fn begin_apply(&mut self) {
        self.set_busy("正在准备…");
    }

    /// Applies a coalesced progress report while an operation is busy.
    pub fn apply_progress(&mut self, progress: &ProgressReport) {
        if !self.state.busy {
            return;
        }
        if !progress.message.trim().is_empty() {
            self.state.status = progress.message.clone();
        }
        let downloading = progress.stage == "download";
        let percent = progress
            .percent
            .map(|p| p.min(100))
            .or_else(|| match (progress.received_bytes, progress.total_bytes) {
                (Some(received), Some(total)) if total > 0 => Some(clamp_percent(received, total)),
                _ => None,
            });

        if downloading && let Some(pct) = percent {
            self.state.progress_indeterminate = false;
            self.state.progress_percent = pct;
        } else {
            self.state.progress_indeterminate = true;
            self.state.progress_percent = 0;
        }

        self.state.detail = if downloading {
            match (progress.received_bytes, progress.total_bytes) {
                (Some(received), Some(total)) if total > 0 => {
                    format!("{} / {}", format_megabytes(received), format_megabytes(total))
                }
                (Some(received), _) => format_megabytes(received),
                _ => String::new(),
            }
        } else {
            String::new()
        };
    }

    /// Handles a completed install/update operation.
    pub fn finish_apply(&mut self, result: Result<ApplyResult, String>, now: Instant) {
        let apply = match result {
            Ok(apply) => apply,
            Err(err) => {
                self.set_idle_state(
                    &format!("安装失败：{err}"),
                    PrimaryAction::RetryApply,
                    Some("重试"),
                );
                return;
            }
        };

        if !apply.success {
            let error = non_empty(apply.error.as_deref()).unwrap_or("未知错误。");
            let rollback_incomplete = error.contains("回滚未完成")
                || error.to_ascii_lowercase().contains("rollback incomplete");
            let has_previous = non_empty(apply.from_version.as_deref())
                .is_some_and(|version| version != "0.0.0");
            let note = if !rollback_incomplete && has_previous {
                "\n原来的版本没有受到影响。"
            } else {
                ""
            };
            self.set_idle_state(
                &format!("安装失败：{error}{note}"),
                PrimaryAction::RetryApply,
                Some("重试"),
            );
            return;
        }

        if apply.up_to_date {
            let version = non_empty(apply.to_version.as_deref())
                .or_else(|| non_empty(apply.from_version.as_deref()))
                .unwrap_or("");
            self.set_idle_state(
                &format!("已是最新版本 {version}"),
                PrimaryAction::Open,
                Some("打开 MyPowerTools"),
            );
            return;
        }

        self.state.busy = false;
        self.state.completed = true;
        self.state.action = PrimaryAction::None;
        self.state.progress_visible = true;
        self.state.progress_indeterminate = false;
        self.state.progress_percent = 100;
        self.state.status = "完成，正在打开 MyPowerTools…".to_owned();
        self.state.detail = match non_empty(apply.to_version.as_deref()) {
            Some(to) => format!("已安装版本 {to}"),
            None => String::new(),
        };
        self.state.primary_visible = true;
        self.state.primary_enabled = false;
        self.state.primary_label = "完成".to_owned();
        self.state.quit_enabled = false;
        self.state.shutdown_deadline = Some(now + Duration::from_secs(AUTO_CLOSE_DELAY_SECS));
    }

    /// Guards window close requests while an install/update swap is active.
    pub fn try_close(&mut self) -> bool {
        if self.state.busy {
            self.state.detail = "正在安装，请等待完成后再退出。".to_owned();
            return false;
        }
        true
    }

    /// Sets an error message when launching the installed app bundle fails.
    pub fn set_open_missing(&mut self) {
        self.set_idle_state(
            "找不到已安装的 MyPowerTools，请重新检查。",
            PrimaryAction::RetryCheck,
            Some("重试"),
        );
    }

    /// Displays an error when `/usr/bin/open` fails to launch `MyPowerTools.app`.
    pub fn set_open_error(&mut self, error: &str) {
        self.set_idle_state(
            &format!("无法打开 MyPowerTools：{error}"),
            PrimaryAction::Open,
            Some("打开 MyPowerTools"),
        );
    }

    fn set_busy(&mut self, status: &str) {
        self.state.busy = true;
        self.state.completed = false;
        self.state.shutdown_deadline = None;
        self.state.action = PrimaryAction::None;
        self.state.status = status.to_owned();
        self.state.detail.clear();
        self.state.progress_visible = true;
        self.state.progress_indeterminate = true;
        self.state.progress_percent = 0;
        self.state.primary_visible = true;
        self.state.primary_enabled = false;
        self.state.primary_label = "请稍候".to_owned();
        self.state.quit_enabled = false;
    }

    fn set_idle_state(&mut self, status: &str, action: PrimaryAction, primary_label: Option<&str>) {
        self.state.busy = false;
        self.state.completed = false;
        self.state.shutdown_deadline = None;
        self.state.action = action;
        self.state.status = status.to_owned();
        self.state.detail.clear();
        // Progress bar stays hidden at rest so no animation runs while waiting for a click.
        self.state.progress_visible = false;
        self.state.progress_indeterminate = false;
        self.state.progress_percent = 0;
        self.state.primary_visible = action != PrimaryAction::None;
        self.state.primary_enabled = action != PrimaryAction::None;
        self.state.primary_label = primary_label.unwrap_or("").to_owned();
        self.state.quit_enabled = true;
    }
}

/// Computes clamped percentage `0..=100` from byte counters.
pub fn clamp_percent(received: u64, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    ((u128::from(received).saturating_mul(100)) / u128::from(total)).min(100) as u8
}

/// Formats a byte count as MiB with one decimal place (`"12.5 MB"`).
pub fn format_megabytes(bytes: u64) -> String {
    format!("{:.1} MB", (bytes as f64) / 1024.0 / 1024.0)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_macos_disables_install_and_hides_progress() {
        let ctrl = InstallerController::new(false, false);
        assert!(!ctrl.state.busy);
        assert!(!ctrl.state.progress_visible);
        assert!(!ctrl.state.primary_visible);
        assert!(ctrl.state.quit_enabled);
        assert!(ctrl.state.status.contains("仅适用于 macOS"));
    }

    #[test]
    fn check_states_cover_fresh_update_downgrade_current_and_error() {
        let mut ctrl = InstallerController::new(true, true);
        let auto = ctrl.finish_check(Ok(CheckResult {
            installed: false,
            available: true,
            latest_version: Some("0.4.0".to_owned()),
            ..CheckResult::default()
        }));
        assert!(!auto);
        assert_eq!(ctrl.state.action, PrimaryAction::Install);
        assert_eq!(ctrl.state.primary_label, "安装 MyPowerTools");

        let auto_update = ctrl.finish_check(Ok(CheckResult {
            installed: true,
            available: true,
            current_version: Some("0.3.26".to_owned()),
            latest_version: Some("0.4.0".to_owned()),
            reason: Some("update-available".to_owned()),
            ..CheckResult::default()
        }));
        assert!(auto_update);
        assert_eq!(ctrl.state.primary_label, "更新到 0.4.0");

        ctrl.finish_check(Ok(CheckResult {
            installed: true,
            available: false,
            current_version: Some("0.5.0".to_owned()),
            latest_version: Some("0.4.0".to_owned()),
            reason: Some("downgrade-blocked".to_owned()),
            ..CheckResult::default()
        }));
        assert_eq!(ctrl.state.action, PrimaryAction::Open);
        assert!(ctrl.state.status.contains("无需更新"));

        ctrl.finish_check(Ok(CheckResult {
            installed: true,
            available: false,
            current_version: Some("0.4.0".to_owned()),
            latest_version: Some("0.4.0".to_owned()),
            reason: Some("up-to-date".to_owned()),
            ..CheckResult::default()
        }));
        assert!(ctrl.state.status.contains("已是最新版本 0.4.0"));

        ctrl.finish_check(Err("network down".to_owned()));
        assert_eq!(ctrl.state.action, PrimaryAction::RetryCheck);
        assert_eq!(ctrl.state.primary_label, "重试");
    }

    #[test]
    fn apply_failure_only_claims_previous_version_intact_when_rollback_did_not_fail() {
        let now = Instant::now();
        let mut ctrl = InstallerController::new(false, true);
        ctrl.begin_apply();
        assert!(!ctrl.try_close());
        assert_eq!(ctrl.state.detail, "正在安装，请等待完成后再退出。");

        ctrl.finish_apply(
            Ok(ApplyResult {
                success: false,
                from_version: Some("0.3.26".to_owned()),
                error: Some("签名校验失败".to_owned()),
                ..ApplyResult::default()
            }),
            now,
        );
        assert!(ctrl.state.status.contains("原来的版本没有受到影响。"));
        assert_eq!(ctrl.state.action, PrimaryAction::RetryApply);

        ctrl.finish_apply(
            Ok(ApplyResult {
                success: false,
                from_version: Some("0.3.26".to_owned()),
                error: Some("回滚未完成：权限不足".to_owned()),
                rolled_back: Some(false),
                ..ApplyResult::default()
            }),
            now,
        );
        assert!(!ctrl.state.status.contains("原来的版本没有受到影响。"));

        ctrl.finish_apply(
            Ok(ApplyResult {
                success: false,
                from_version: Some("0.0.0".to_owned()),
                error: Some("网络中断".to_owned()),
                ..ApplyResult::default()
            }),
            now,
        );
        assert!(!ctrl.state.status.contains("原来的版本没有受到影响。"));
    }

    #[test]
    fn progress_coalescing_keeps_only_newest_report_and_formats_megabytes() {
        let slot = ProgressSlot::new();
        assert!(slot.push(ProgressReport {
            stage: "download".to_owned(),
            message: "下载 1".to_owned(),
            received_bytes: Some(1024),
            total_bytes: Some(4096),
            percent: Some(25),
            asset: None,
        }));
        assert!(!slot.push(ProgressReport {
            stage: "download".to_owned(),
            message: "下载 2".to_owned(),
            received_bytes: Some(5 * 1024 * 1024),
            total_bytes: Some(10 * 1024 * 1024),
            percent: None,
            asset: None,
        }));
        let newest = slot.take().expect("newest report");
        let mut ctrl = InstallerController::new(false, true);
        ctrl.begin_apply();
        ctrl.apply_progress(&newest);
        assert!(!ctrl.state.progress_indeterminate);
        assert_eq!(ctrl.state.progress_percent, 50);
        assert_eq!(ctrl.state.detail, "5.0 MB / 10.0 MB");
    }

    #[test]
    fn apply_success_sets_complete_state_and_auto_close_deadline() {
        let now = Instant::now();
        let mut ctrl = InstallerController::new(false, true);
        ctrl.begin_apply();
        ctrl.finish_apply(
            Ok(ApplyResult {
                success: true,
                to_version: Some("0.4.0".to_owned()),
                ..ApplyResult::default()
            }),
            now,
        );
        assert!(!ctrl.state.busy);
        assert!(ctrl.state.completed);
        assert!(!ctrl.state.progress_indeterminate);
        assert_eq!(ctrl.state.progress_percent, 100);
        assert_eq!(ctrl.state.primary_label, "完成");
        assert!(!ctrl.state.primary_enabled);
        assert!(!ctrl.state.quit_enabled);
        assert!(ctrl.state.shutdown_deadline.is_some());
    }
}
