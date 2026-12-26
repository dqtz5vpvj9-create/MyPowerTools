//! Unprivileged Win+Space -> Left-Shift keyboard remapper helper for MyPowerTools.
//!
//! Windows reserves Win+Space for input-method switching, so on Windows the standalone
//! helper installs a user-session `WH_KEYBOARD_LL` hook governed by the JSON toggle file
//! `<data-root>/state/tools/ime-manager/win-space-shift.json`.
//!
//! The remapper state machine and configuration validation are pure and run on every
//! platform so deterministic tests never install system hooks or touch user profiles.

pub mod config;
pub mod state;
#[cfg(windows)]
mod win_hook;

use std::path::{Path, PathBuf};

pub use config::{
    CONFIG_REL_PATH, CliError, DEFAULT_TASK_NAME, HOST_FILE_NAME, MAX_CONFIG_BYTES, RemapOptions,
    TASK_STATE_REL_PATH, config_path_for, contains_reparse_point_within, is_reparse_point,
    is_win_space_shift_enabled, is_win_space_shift_enabled_under, parse_cli_args,
    resolve_default_data_root,
};
pub use state::{
    INJECTED_MARKER, KeyEvent, KeyEventKind, LLKHF_INJECTED, RemapDecision, RemapStateMachine,
    SynthesizedKey, VK_LSHIFT, VK_LWIN, VK_RWIN, VK_SPACE, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN,
    WM_SYSKEYUP,
};

/// Errors returned by the Win+Space remapper runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemapError {
    /// Failed to install the low-level keyboard hook on Windows.
    HookInstallFailed { win32_error: u32 },
    /// Background thread panicked or failed to start cleanly.
    ThreadStartFailed(String),
    /// The supplied data root path is invalid.
    InvalidDataRoot(String),
}

impl std::fmt::Display for RemapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HookInstallFailed { win32_error } => {
                write!(f, "SetWindowsHookExW failed with Win32 error {win32_error}")
            }
            Self::ThreadStartFailed(msg) => write!(f, "remapper thread failed to start: {msg}"),
            Self::InvalidDataRoot(msg) => write!(f, "invalid data root: {msg}"),
        }
    }
}

impl std::error::Error for RemapError {}

/// Lifecycle handle for the background Win+Space -> Left-Shift remapper.
///
/// Dropping the handle stops the configuration poller, posts `WM_QUIT` to the hook
/// thread (on Windows), releases any held synthesized key state, and joins the thread.
pub struct WinSpaceShiftRemapper {
    data_root: PathBuf,
    config_path: PathBuf,
    #[cfg(windows)]
    inner: Option<win_hook::WindowsRemapperHandle>,
    #[cfg(not(windows))]
    started: bool,
}

impl WinSpaceShiftRemapper {
    /// Constructs a remapper watching `<data_root>/state/tools/ime-manager/win-space-shift.json`.
    pub fn new(data_root: impl AsRef<Path>) -> Self {
        let root = data_root.as_ref().to_path_buf();
        Self {
            config_path: config_path_for(&root),
            data_root: root,
            #[cfg(windows)]
            inner: None,
            #[cfg(not(windows))]
            started: false,
        }
    }

    /// Returns the resolved data root directory.
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    /// Returns the resolved toggle configuration file path.
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Starts the remapper in a background thread.
    ///
    /// On non-Windows platforms this is a safe no-op returning `Ok(())`, matching the
    /// legacy `MyPowerTools.InputRemapHost` contract.
    pub fn start(&mut self) -> Result<(), RemapError> {
        #[cfg(windows)]
        {
            if self.inner.is_some() {
                return Ok(());
            }
            let handle = win_hook::WindowsRemapperHandle::start(
                self.data_root.clone(),
                self.config_path.clone(),
            )?;
            self.inner = Some(handle);
            Ok(())
        }
        #[cfg(not(windows))]
        {
            self.started = true;
            Ok(())
        }
    }

    /// Waits for the remapper loop to terminate (e.g., via `WM_QUIT` or `stop()`).
    pub fn wait(&mut self) -> Result<(), RemapError> {
        #[cfg(windows)]
        {
            if let Some(handle) = self.inner.take() {
                return handle.join();
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = self.started;
            Ok(())
        }
    }

    /// Stops the remapper and waits for clean teardown.
    pub fn stop(&mut self) {
        #[cfg(windows)]
        {
            if let Some(handle) = self.inner.take() {
                handle.stop_and_join();
            }
        }
        #[cfg(not(windows))]
        {
            self.started = false;
        }
    }
}

impl Drop for WinSpaceShiftRemapper {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Runs the standalone remapper on the current thread until terminated.
///
/// On non-Windows targets this returns `Ok(())` immediately without error.
pub fn run_blocking(data_root: &Path) -> Result<(), RemapError> {
    if data_root.as_os_str().is_empty() {
        return Err(RemapError::InvalidDataRoot(
            "data root must not be empty".to_owned(),
        ));
    }
    let config_path = config_path_for(data_root);
    #[cfg(windows)]
    {
        win_hook::run_on_current_thread(data_root.to_path_buf(), config_path)
    }
    #[cfg(not(windows))]
    {
        let _ = config_path;
        Ok(())
    }
}

/// Parses CLI arguments and executes the standalone remapper helper.
///
/// Returns exit code `0` on clean exit (or non-Windows), `2` on invalid CLI arguments,
/// and `1` if the Windows keyboard hook could not be installed.
pub fn run_cli<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let env_data_root = std::env::var("MPT_DATA_ROOT").ok();
    let default_root = resolve_default_data_root();
    let collected: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let options = match parse_cli_args(&collected, env_data_root.as_deref(), default_root) {
        Ok(opts) => opts,
        Err(_) => return 2,
    };
    if run_blocking(&options.data_root).is_ok() {
        0
    } else {
        1
    }
}
