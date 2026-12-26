//! POSIX helpers (macOS and Linux) for process-group tree termination, parent PID
//! monitoring, and safe external URL opening.
//!
//! Zero external crates required.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use url::Url;

use crate::error::HostError;
use crate::policy::OriginPolicy;

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;
const ESRCH: i32 = 3;
const EPERM: i32 = 1;

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn getppid() -> i32;
    #[cfg(target_os = "macos")]
    fn __error() -> *mut i32;
    #[cfg(not(target_os = "macos"))]
    fn __errno_location() -> *mut i32;
}

fn last_errno() -> i32 {
    unsafe {
        #[cfg(target_os = "macos")]
        {
            *__error()
        }
        #[cfg(not(target_os = "macos"))]
        {
            *__errno_location()
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct OsChildTreeHandle;

pub(crate) fn is_process_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    let rc = unsafe { kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    last_errno() == EPERM
}

pub(crate) fn wait_for_process_exit(pid: u32, stop: &AtomicBool) -> bool {
    if pid == 0 {
        return true;
    }
    while !stop.load(Ordering::SeqCst) {
        if !is_process_alive(pid) {
            return true;
        }
        // If our kernel parent reparented us to PID 1 while matching `pid`, exit immediately.
        let ppid = unsafe { getppid() };
        if ppid <= 1 && pid != 1 && !is_process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    false
}

pub(crate) fn prepare_child_tree(command: &mut Command) -> Result<OsChildTreeHandle, HostError> {
    // Isolate child and any descendants into a fresh process group so signaling
    // `-pgid` tears down the entire tree deterministically.
    command.process_group(0);
    Ok(OsChildTreeHandle)
}

pub(crate) fn attach_child_tree(
    _handle: &OsChildTreeHandle,
    _child: &Child,
) -> Result<(), HostError> {
    Ok(())
}

pub(crate) fn terminate_child_tree(_handle: &OsChildTreeHandle, pid: u32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    let pgid = -(pid as i32);
    let rc = unsafe { kill(pgid, SIGTERM) };
    if rc != 0 && last_errno() == ESRCH {
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        if unsafe { kill(pgid, 0) } != 0 && last_errno() == ESRCH {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        let _ = kill(pgid, SIGKILL);
    }
}

pub(crate) fn open_external_url(url: &Url) -> Result<(), HostError> {
    if !OriginPolicy::is_external_url_allowed(url) {
        return Err(HostError::external_fallback_denied(
            "External URL must use http or https without embedded credentials.",
        ));
    }
    #[cfg(target_os = "macos")]
    let status = Command::new("/usr/bin/open")
        .arg("--")
        .arg(url.as_str())
        .status()
        .map_err(|_| HostError::process("Failed to invoke /usr/bin/open."))?;
    #[cfg(not(target_os = "macos"))]
    let status = Command::new("xdg-open")
        .arg(url.as_str())
        .status()
        .map_err(|_| HostError::process("Failed to invoke xdg-open."))?;
    if !status.success() {
        return Err(HostError::process(
            "Platform browser opener exited with a non-zero status.",
        ));
    }
    Ok(())
}

pub(crate) fn local_data_root() -> Result<PathBuf, HostError> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| HostError::unavailable("HOME environment variable is unavailable."))?;
    #[cfg(target_os = "macos")]
    {
        Ok(PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("MyPowerTools"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return Ok(PathBuf::from(xdg).join("MyPowerTools"));
        }
        Ok(PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("MyPowerTools"))
    }
}
