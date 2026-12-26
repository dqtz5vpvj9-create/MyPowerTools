//! Safe process lifecycle: parent liveness monitoring and child-tree termination.

use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::error::HostError;
use crate::platform;

/// Abstracts process liveness checks so parent-exit logic is deterministically testable.
pub trait ProcessProbe: Send + Sync {
    fn is_alive(&self, pid: u32) -> bool;
}

/// Real OS process probe.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessProbe;

impl ProcessProbe for SystemProcessProbe {
    fn is_alive(&self, pid: u32) -> bool {
        platform::is_process_alive(pid)
    }
}

/// Validates that a supplied parent PID is non-zero and not our own PID.
pub fn validate_parent_pid(parent_pid: u32) -> Result<(), HostError> {
    if parent_pid == 0 {
        return Err(HostError::invalid_argument(
            "Parent PID must be greater than 0.",
        ));
    }
    if parent_pid == std::process::id() {
        return Err(HostError::policy_violation(
            "Parent PID cannot match the web host's own PID.",
        ));
    }
    Ok(())
}

/// Spawns a background watcher that fires `on_parent_exit` once when `parent_pid` exits.
///
/// Dropping `ParentWatcher` stops the watcher cleanly without invoking `on_parent_exit`.
/// On Windows, the OS watcher blocks directly on `WaitForSingleObject` with zero polling.
pub struct ParentWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ParentWatcher {
    /// Starts watching `parent_pid` with the OS-native wait mechanism.
    pub fn start_system(
        parent_pid: u32,
        on_parent_exit: impl FnOnce() + Send + 'static,
    ) -> Result<Self, HostError> {
        validate_parent_pid(parent_pid)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("mpt-web-parent-watch".to_owned())
            .spawn(move || {
                let exited = platform::wait_for_process_exit(parent_pid, &stop_clone);
                if exited && !stop_clone.load(Ordering::SeqCst) {
                    on_parent_exit();
                }
            })
            .map_err(|err| HostError::process(format!("Failed to start parent watcher: {err}")))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    /// Starts watching `parent_pid` using a custom `ProcessProbe` (for deterministic tests).
    pub fn start_with_probe<P: ProcessProbe + 'static>(
        parent_pid: u32,
        probe: P,
        poll_interval: Duration,
        on_parent_exit: impl FnOnce() + Send + 'static,
    ) -> Result<Self, HostError> {
        validate_parent_pid(parent_pid)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("mpt-web-parent-probe".to_owned())
            .spawn(move || {
                while !stop_clone.load(Ordering::SeqCst) {
                    if !probe.is_alive(parent_pid) {
                        if !stop_clone.load(Ordering::SeqCst) {
                            on_parent_exit();
                        }
                        return;
                    }
                    thread::sleep(poll_interval);
                }
            })
            .map_err(|err| HostError::process(format!("Failed to start parent watcher: {err}")))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ParentWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Do not deadlock if dropped from within the callback thread itself.
        if let Some(handle) = self.handle.take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

/// Manages a spawned child process and ensures its entire process tree is killed on shutdown
/// or when the guard is dropped.
///
/// - On Windows: creates a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and spawns
///   with `CREATE_NO_WINDOW`.
/// - On Unix: spawns in a dedicated process group (`process_group(0)`) and signals `-pgid`.
pub struct ChildTreeGuard {
    child: Option<Child>,
    pid: u32,
    os_guard: platform::OsChildTreeHandle,
    terminated: bool,
}

impl ChildTreeGuard {
    /// Spawns `command` inside an isolated, kill-on-close process tree.
    pub fn spawn(command: &mut Command) -> Result<Self, HostError> {
        let os_guard = platform::prepare_child_tree(command)?;
        let child = command
            .spawn()
            .map_err(|err| HostError::process(format!("Failed to spawn child process: {err}")))?;
        let pid = child.id();
        if let Err(err) = platform::attach_child_tree(&os_guard, &child) {
            let mut guard = Self {
                child: Some(child),
                pid,
                os_guard,
                terminated: false,
            };
            guard.terminate_tree();
            return Err(err);
        }
        Ok(Self {
            child: Some(child),
            pid,
            os_guard,
            terminated: false,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>, HostError> {
        match self.child.as_mut() {
            Some(child) => child.try_wait().map_err(HostError::from),
            None => Ok(None),
        }
    }

    /// Gracefully requests termination of the entire child tree, escalating to forced kill.
    pub fn terminate_tree(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        platform::terminate_child_tree(&self.os_guard, self.pid);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Releases handle without forcefully killing if the child already exited cleanly.
    pub fn wait(mut self) -> Result<std::process::ExitStatus, HostError> {
        self.terminated = true;
        let Some(mut child) = self.child.take() else {
            return Err(HostError::process("Child process handle was already consumed."));
        };
        child.wait().map_err(HostError::from)
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        if !self.terminated {
            self.terminate_tree();
        }
    }
}

/// Coordinates multiple child trees with one shared shutdown flag.
#[derive(Default)]
pub struct ChildTreeRegistry {
    shutdown: Arc<AtomicBool>,
    children: std::sync::Mutex<Vec<ChildTreeGuard>>,
}

impl ChildTreeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn register(&self, mut guard: ChildTreeGuard) -> Result<(), HostError> {
        if self.shutdown.load(Ordering::SeqCst) {
            guard.terminate_tree();
            return Err(HostError::process("Host is already shutting down."));
        }
        self.children
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(guard);
        Ok(())
    }

    pub fn terminate_all(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let mut guards = self.children.lock().unwrap_or_else(|p| p.into_inner());
        for guard in guards.iter_mut() {
            guard.terminate_tree();
        }
        guards.clear();
    }
}

impl Drop for ChildTreeRegistry {
    fn drop(&mut self) {
        self.terminate_all();
    }
}
