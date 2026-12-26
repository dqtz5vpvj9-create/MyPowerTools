//! Hidden child process execution with timeout, cancellation, and kill-on-timeout.
//!
//! Mirrors `SmartBirdCommandProcess.ReadCommandAsync` while ensuring no console window
//! is ever created on Windows (`CREATE_NO_WINDOW`).

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug)]
pub enum ProcessRunError {
    NotFound,
    TimedOut,
    Io(String),
}

pub async fn run_command(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<CommandOutput, ProcessRunError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ProcessRunError::NotFound
        } else {
            ProcessRunError::Io(err.to_string())
        }
    })?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let wait_future = async {
        let stdout_task = async move {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stdout_pipe {
                let _ = pipe.read_to_end(&mut buf).await;
            }
            String::from_utf8_lossy(&buf).into_owned()
        };
        let stderr_task = async move {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stderr_pipe {
                let _ = pipe.read_to_end(&mut buf).await;
            }
            String::from_utf8_lossy(&buf).into_owned()
        };
        let (status, stdout, stderr) = tokio::join!(child.wait(), stdout_task, stderr_task);
        let status = status.map_err(|e| ProcessRunError::Io(e.to_string()))?;
        Ok::<CommandOutput, ProcessRunError>(CommandOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    };

    match tokio::time::timeout(timeout, wait_future).await {
        Ok(res) => res,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(ProcessRunError::TimedOut)
        }
    }
}
