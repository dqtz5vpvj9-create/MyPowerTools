//! Protected interactive task installer for the Win+Space -> Left-Shift remapper.
//!
//! Port of `MyPowerTools.Broker/WindowsInputRemapTaskInstaller.cs`.
//! Installs the separate unprivileged `MyPowerTools.InputRemapHost.exe` helper into
//! `<ProgramFiles>\MyPowerTools\InputRemap\` and registers its logon task cleanly.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::protected::{
    already_matches_sha256, is_reparse_point, normalize_lexical, protected_program_files_roots,
    reject_device_or_ads_path, rename_replace, resolve_system_executable, run_hidden_process,
    sha256_file_raw, try_delete_file, write_new_file_synced,
};
use crate::time_util::{Timestamp, random_hex_token};

pub use mpt_remap::{DEFAULT_TASK_NAME, HOST_FILE_NAME};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InputRemapTaskState {
    pub task_name: String,
    pub protected_host_path: String,
    pub source_length: u64,
    pub source_write_time_utc_ticks: i64,
    pub installed_at: String,
}

/// Injectable paths for testing task installation without touching `Program Files`.
#[derive(Debug, Clone)]
pub struct TaskInstallerPaths {
    pub protected_host_path: PathBuf,
    pub task_name: String,
}

impl TaskInstallerPaths {
    pub fn default_windows() -> Result<Self, String> {
        let program_files = protected_program_files_roots()
            .into_iter()
            .next()
            .ok_or_else(|| "Windows Program Files directory is unavailable.".to_owned())?;
        Ok(Self {
            protected_host_path: program_files
                .join("MyPowerTools")
                .join("InputRemap")
                .join(HOST_FILE_NAME),
            task_name: DEFAULT_TASK_NAME.to_owned(),
        })
    }
}

/// Injectable `schtasks.exe` runner so unit tests never register real scheduled tasks.
pub trait TaskSchedulerRunner: Send + Sync {
    fn run_schtasks(&self, args: &[String], diagnostic_log: Option<&Path>) -> bool;
    fn current_user_sid(&self) -> Result<String, String>;
}

pub struct LiveTaskSchedulerRunner;

impl TaskSchedulerRunner for LiveTaskSchedulerRunner {
    fn run_schtasks(&self, args: &[String], diagnostic_log: Option<&Path>) -> bool {
        #[cfg(windows)]
        {
            let Ok(schtasks) = resolve_system_executable("schtasks.exe") else {
                write_diagnostic(diagnostic_log, "Could not resolve trusted schtasks.exe");
                return false;
            };
            match run_hidden_process(
                &schtasks,
                args,
                schtasks.parent(),
                Duration::from_secs(15),
                128 * 1024,
            ) {
                Ok((code, stdout, stderr)) => {
                    if code != 0 {
                        let detail = format!("{stderr}{stdout}");
                        if !detail.trim().is_empty() {
                            write_diagnostic(
                                diagnostic_log,
                                &format!(
                                    "schtasks failed ({code}) [{}]: {}",
                                    args.join(" "),
                                    detail.trim()
                                ),
                            );
                        }
                    }
                    code == 0
                }
                Err(err) => {
                    write_diagnostic(
                        diagnostic_log,
                        &format!("Could not run schtasks.exe [{}]: {err}", args.join(" ")),
                    );
                    false
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (
                args,
                diagnostic_log,
                resolve_system_executable,
                run_hidden_process,
            );
            false
        }
    }

    fn current_user_sid(&self) -> Result<String, String> {
        #[cfg(windows)]
        {
            crate::win_native::current_process_user_sid()
        }
        #[cfg(not(windows))]
        {
            Err("Windows user SID is unavailable on this platform.".to_owned())
        }
    }
}

pub struct WindowsInputRemapTaskInstaller;

impl WindowsInputRemapTaskInstaller {
    pub fn state_path(data_root: &Path) -> PathBuf {
        let mut path = normalize_lexical(data_root);
        for seg in mpt_remap::TASK_STATE_REL_PATH.split('/') {
            path.push(seg);
        }
        path
    }

    pub fn diagnostic_log_path(data_root: &Path) -> PathBuf {
        normalize_lexical(data_root)
            .join("logs")
            .join("input-remap-task-installer.log")
    }

    pub fn read_state(data_root: &Path) -> Option<InputRemapTaskState> {
        let path = Self::state_path(data_root);
        if !path.is_file() || is_reparse_point(&path) {
            return None;
        }
        let raw = fs::read_to_string(&path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn is_installed_for_source(
        data_root: &Path,
        source_path: &Path,
        protected_host_path: &Path,
    ) -> bool {
        let Ok(meta) = fs::metadata(source_path) else {
            return false;
        };
        if !meta.is_file() || is_reparse_point(source_path) {
            return false;
        }
        let Some(state) = Self::read_state(data_root) else {
            return false;
        };
        let Some(write_ticks) = file_mtime_dotnet_ticks(&meta) else {
            return false;
        };
        state.source_length == meta.len()
            && state.source_write_time_utc_ticks == write_ticks
            && protected_host_path.is_file()
            && !is_reparse_point(protected_host_path)
    }

    /// Installs the protected remapper helper and registers its logon task.
    ///
    /// Returns `0` on success, `2` on invalid source, `3` on task registration failure,
    /// and `4` if task registration succeeded but immediate launch failed.
    pub fn install_with(
        data_root: &Path,
        source_path: &Path,
        paths: &TaskInstallerPaths,
        runner: &dyn TaskSchedulerRunner,
        require_windows: bool,
    ) -> i32 {
        if require_windows && !cfg!(windows) {
            return 0;
        }

        let data_root_text = data_root.to_string_lossy();
        if data_root_text.trim().is_empty()
            || data_root_text.contains('\0')
            || reject_device_or_ads_path(data_root).is_err()
        {
            return 2;
        }

        let log_path = Self::diagnostic_log_path(data_root);
        write_diagnostic(
            Some(&log_path),
            &format!(
                "Install requested. source={}; dataRoot={}",
                source_path.display(),
                data_root.display()
            ),
        );

        let full_source = normalize_lexical(source_path);
        let name_ok = full_source
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(HOST_FILE_NAME));
        if reject_device_or_ads_path(&full_source).is_err()
            || !full_source.is_file()
            || !name_ok
            || is_reparse_point(&full_source)
        {
            write_diagnostic(
                Some(&log_path),
                &format!("Source validation failed: {}", full_source.display()),
            );
            return 2;
        }

        let protected_host = &paths.protected_host_path;
        let Some(protected_dir) = protected_host.parent() else {
            return 2;
        };
        if fs::create_dir_all(protected_dir).is_err() || is_reparse_point(protected_dir) {
            write_diagnostic(
                Some(&log_path),
                "Protected directory creation or validation failed.",
            );
            return 3;
        }

        // Stop any earlier instance before replacing its image.
        let _ = runner.run_schtasks(
            &["/End".to_owned(), "/TN".to_owned(), paths.task_name.clone()],
            Some(&log_path),
        );

        if let Err(err) = copy_to_protected_location(&full_source, protected_host) {
            write_diagnostic(
                Some(&log_path),
                &format!("Protected host copy failed: {err}"),
            );
            return 3;
        }

        let user_sid = match runner.current_user_sid() {
            Ok(sid) if !sid.trim().is_empty() => sid,
            _ => {
                write_diagnostic(Some(&log_path), "The current Windows identity has no SID.");
                return 3;
            }
        };

        let nonce = random_hex_token(16).unwrap_or_else(|_| "0000000000000000".to_owned());
        let xml_path = protected_dir.join(format!(".{HOST_FILE_NAME}.{nonce}.xml"));
        let xml = build_task_xml(&user_sid, protected_host, data_root);
        let write_ok = write_utf16le_bom(&xml_path, &xml).is_ok();
        let created = write_ok
            && runner.run_schtasks(
                &[
                    "/Create".to_owned(),
                    "/TN".to_owned(),
                    paths.task_name.clone(),
                    "/XML".to_owned(),
                    xml_path.to_string_lossy().into_owned(),
                    "/F".to_owned(),
                ],
                Some(&log_path),
            );
        try_delete_file(&xml_path);
        if !created {
            write_diagnostic(Some(&log_path), "Task registration failed.");
            return 3;
        }

        let meta = match fs::metadata(&full_source) {
            Ok(m) => m,
            Err(_) => return 3,
        };
        let state = InputRemapTaskState {
            task_name: paths.task_name.clone(),
            protected_host_path: protected_host.to_string_lossy().into_owned(),
            source_length: meta.len(),
            source_write_time_utc_ticks: file_mtime_dotnet_ticks(&meta).unwrap_or(0),
            installed_at: Timestamp::now_utc().to_rfc3339(),
        };
        let state_path = Self::state_path(data_root);
        let Some(state_parent) = state_path.parent() else {
            return 3;
        };
        if fs::create_dir_all(state_parent).is_err() || is_reparse_point(state_parent) {
            write_diagnostic(Some(&log_path), "Task state directory creation failed.");
            return 3;
        }
        let json = match serde_json::to_string_pretty(&state) {
            Ok(text) => text,
            Err(_) => return 3,
        };
        if is_reparse_point(&state_path) {
            write_diagnostic(Some(&log_path), "Task state path is a reparse point.");
            return 3;
        }
        let state_tmp = state_path.with_file_name(format!(
            ".{}.{}.tmp",
            state_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("state"),
            random_hex_token(16).unwrap_or_else(|_| "tmp".to_owned())
        ));
        let write_state_res = write_new_file_synced(&state_tmp, json.as_bytes())
            .and_then(|()| rename_replace(&state_tmp, &state_path));
        if write_state_res.is_err() {
            try_delete_file(&state_tmp);
            write_diagnostic(Some(&log_path), "Task state write failed.");
            return 3;
        }

        if !runner.run_schtasks(
            &["/Run".to_owned(), "/TN".to_owned(), paths.task_name.clone()],
            Some(&log_path),
        ) {
            write_diagnostic(Some(&log_path), "Task start failed after registration.");
            return 4;
        }

        write_diagnostic(
            Some(&log_path),
            &format!(
                "Install completed. protectedHost={}",
                protected_host.display()
            ),
        );
        0
    }

    pub fn install(data_root: &Path, source_path: &Path) -> i32 {
        if !cfg!(windows) {
            return 0;
        }
        let Ok(paths) = TaskInstallerPaths::default_windows() else {
            return 3;
        };
        Self::install_with(
            data_root,
            source_path,
            &paths,
            &LiveTaskSchedulerRunner,
            true,
        )
    }

    pub fn uninstall_with(
        data_root: &Path,
        paths: &TaskInstallerPaths,
        runner: &dyn TaskSchedulerRunner,
        require_windows: bool,
    ) -> i32 {
        if require_windows && !cfg!(windows) {
            return 0;
        }
        let log_path = Self::diagnostic_log_path(data_root);
        write_diagnostic(
            Some(&log_path),
            &format!("Uninstall requested. dataRoot={}", data_root.display()),
        );
        let _ = runner.run_schtasks(
            &["/End".to_owned(), "/TN".to_owned(), paths.task_name.clone()],
            Some(&log_path),
        );
        let _ = runner.run_schtasks(
            &[
                "/Delete".to_owned(),
                "/TN".to_owned(),
                paths.task_name.clone(),
                "/F".to_owned(),
            ],
            Some(&log_path),
        );
        try_delete_file(&paths.protected_host_path);
        try_delete_file(&Self::state_path(data_root));
        write_diagnostic(Some(&log_path), "Uninstall completed.");
        0
    }

    pub fn uninstall(data_root: &Path) -> i32 {
        if !cfg!(windows) {
            return 0;
        }
        let Ok(paths) = TaskInstallerPaths::default_windows() else {
            return 0;
        };
        Self::uninstall_with(data_root, &paths, &LiveTaskSchedulerRunner, true)
    }

    pub fn enable_task() -> bool {
        LiveTaskSchedulerRunner.run_schtasks(
            &[
                "/Change".to_owned(),
                "/TN".to_owned(),
                DEFAULT_TASK_NAME.to_owned(),
                "/ENABLE".to_owned(),
            ],
            None,
        )
    }

    pub fn disable_task() -> bool {
        let runner = LiveTaskSchedulerRunner;
        let _ = runner.run_schtasks(
            &[
                "/End".to_owned(),
                "/TN".to_owned(),
                DEFAULT_TASK_NAME.to_owned(),
            ],
            None,
        );
        runner.run_schtasks(
            &[
                "/Change".to_owned(),
                "/TN".to_owned(),
                DEFAULT_TASK_NAME.to_owned(),
                "/DISABLE".to_owned(),
            ],
            None,
        )
    }

    pub fn run_task() -> bool {
        LiveTaskSchedulerRunner.run_schtasks(
            &[
                "/Run".to_owned(),
                "/TN".to_owned(),
                DEFAULT_TASK_NAME.to_owned(),
            ],
            None,
        )
    }
}

/// Builds the exact Task Scheduler v1.4 XML definition (UTF-16 declared, caller writes BOM).
pub fn build_task_xml(user_sid: &str, host_path: &Path, data_root: &Path) -> String {
    let command = xml_escape(&host_path.to_string_lossy());
    let arguments = xml_escape(&format!(
        "--data-root {}",
        quote_arg(&data_root.to_string_lossy())
    ));
    let workdir = xml_escape(
        &host_path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    let sid = xml_escape(user_sid);

    [
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>".to_owned(),
        "<Task version=\"1.4\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">"
            .to_owned(),
        "  <RegistrationInfo>".to_owned(),
        "    <Author>MyPowerTools</Author>".to_owned(),
        "    <Description>MyPowerTools Win+Space to Shift input remapper</Description>".to_owned(),
        "  </RegistrationInfo>".to_owned(),
        "  <Triggers>".to_owned(),
        "    <LogonTrigger>".to_owned(),
        "      <Enabled>true</Enabled>".to_owned(),
        format!("      <UserId>{sid}</UserId>"),
        "    </LogonTrigger>".to_owned(),
        "  </Triggers>".to_owned(),
        "  <Principals>".to_owned(),
        "    <Principal id=\"Author\">".to_owned(),
        format!("      <UserId>{sid}</UserId>"),
        "      <LogonType>InteractiveToken</LogonType>".to_owned(),
        "      <RunLevel>HighestAvailable</RunLevel>".to_owned(),
        "    </Principal>".to_owned(),
        "  </Principals>".to_owned(),
        "  <Settings>".to_owned(),
        "    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>".to_owned(),
        "    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>".to_owned(),
        "    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>".to_owned(),
        "    <AllowHardTerminate>true</AllowHardTerminate>".to_owned(),
        "    <StartWhenAvailable>true</StartWhenAvailable>".to_owned(),
        "    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>".to_owned(),
        "    <Enabled>true</Enabled>".to_owned(),
        "    <Hidden>true</Hidden>".to_owned(),
        "    <RestartOnFailure>".to_owned(),
        "      <Interval>PT1M</Interval>".to_owned(),
        "      <Count>3</Count>".to_owned(),
        "    </RestartOnFailure>".to_owned(),
        "  </Settings>".to_owned(),
        "  <Actions Context=\"Author\">".to_owned(),
        "    <Exec>".to_owned(),
        format!("      <Command>{command}</Command>"),
        format!("      <Arguments>{arguments}</Arguments>"),
        format!("      <WorkingDirectory>{workdir}</WorkingDirectory>"),
        "    </Exec>".to_owned(),
        "  </Actions>".to_owned(),
        "</Task>".to_owned(),
    ]
    .join("\r\n")
}

fn copy_to_protected_location(source: &Path, destination: &Path) -> std::io::Result<()> {
    let source_hash = sha256_file_raw(source)?;
    if already_matches_sha256(destination, &source_hash) {
        return Ok(());
    }
    let nonce = random_hex_token(16).unwrap_or_else(|_| "0000000000000000".to_owned());
    let temp = destination.with_file_name(format!(
        "{}.{nonce}.tmp",
        destination
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(HOST_FILE_NAME)
    ));
    let copy_res = (|| -> std::io::Result<()> {
        fs::copy(source, &temp)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rename_replace(&temp, destination) {
                Ok(()) => return Ok(()),
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(err) => return Err(err),
            }
        }
    })();
    if copy_res.is_err() {
        try_delete_file(&temp);
    }
    copy_res
}

fn write_utf16le_bom(path: &Path, text: &str) -> std::io::Result<()> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    fs::write(path, bytes)
}

fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn quote_arg(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut slashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            for _ in 0..(slashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            slashes = 0;
            continue;
        }
        for _ in 0..slashes {
            out.push('\\');
        }
        slashes = 0;
        out.push(ch);
    }
    for _ in 0..(slashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn file_mtime_dotnet_ticks(meta: &fs::Metadata) -> Option<i64> {
    let modified = meta.modified().ok()?;
    let dur = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    let ts = Timestamp::from_unix(dur.as_secs() as i64, dur.subsec_nanos())?;
    ts.to_dotnet_ticks()
}

fn write_diagnostic(path: Option<&Path>, message: &str) {
    let Some(path) = path else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let line = format!("{} {message}\r\n", Timestamp::now_utc().to_rfc3339());
        let _ = file.write_all(line.as_bytes());
    }
}
