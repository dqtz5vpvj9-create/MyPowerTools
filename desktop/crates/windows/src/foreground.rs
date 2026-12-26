//! Foreground window activation permission transfer helpers.
//!
//! Matches `MyPowerTools.App/Program.cs` and `ShellActivationService.cs`, which pass the
//! target Shell PID to `AllowSetForegroundWindow` before sending an activation frame.

use crate::error::PlatformError;

/// Grants `process_id` permission to call `SetForegroundWindow`.
#[cfg(windows)]
pub fn allow_set_foreground_window(process_id: u32) -> Result<(), PlatformError> {
    if process_id == 0 {
        return Err(PlatformError::Validation(
            "Target process id must be non-zero.".to_owned(),
        ));
    }
    let ok = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(process_id)
    };
    if ok == 0 {
        return Err(PlatformError::os("AllowSetForegroundWindow", unsafe {
            windows_sys::Win32::Foundation::GetLastError()
        }));
    }
    Ok(())
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn allow_set_foreground_window(process_id: u32) -> Result<(), PlatformError> {
    if process_id == 0 {
        return Err(PlatformError::Validation(
            "Target process id must be non-zero.".to_owned(),
        ));
    }
    Err(PlatformError::Unsupported(
        "AllowSetForegroundWindow requires Windows.",
    ))
}

/// Resolves the server PID behind an open named-pipe client handle and transfers foreground
/// activation permission to that process.
#[cfg(windows)]
pub fn allow_set_foreground_for_pipe_server(
    pipe_handle: windows_sys::Win32::Foundation::HANDLE,
) -> Result<u32, PlatformError> {
    let mut server_pid = 0u32;
    let ok = unsafe {
        windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(
            pipe_handle,
            &mut server_pid,
        )
    };
    if ok == 0 {
        return Err(PlatformError::os("GetNamedPipeServerProcessId", unsafe {
            windows_sys::Win32::Foundation::GetLastError()
        }));
    }
    if server_pid == 0 {
        return Err(PlatformError::Os {
            operation: "GetNamedPipeServerProcessId",
            code: 0,
            message: "Named pipe server PID was 0.".to_owned(),
        });
    }
    allow_set_foreground_window(server_pid)?;
    Ok(server_pid)
}

/// Resolves the client PID behind an open named-pipe server handle and transfers foreground
/// activation permission to that process.
#[cfg(windows)]
pub fn allow_set_foreground_for_pipe_client(
    pipe_handle: windows_sys::Win32::Foundation::HANDLE,
) -> Result<u32, PlatformError> {
    let mut client_pid = 0u32;
    let ok = unsafe {
        windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(
            pipe_handle,
            &mut client_pid,
        )
    };
    if ok == 0 {
        return Err(PlatformError::os("GetNamedPipeClientProcessId", unsafe {
            windows_sys::Win32::Foundation::GetLastError()
        }));
    }
    if client_pid == 0 {
        return Err(PlatformError::Os {
            operation: "GetNamedPipeClientProcessId",
            code: 0,
            message: "Named pipe client PID was 0.".to_owned(),
        });
    }
    allow_set_foreground_window(client_pid)?;
    Ok(client_pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_pid_is_rejected_before_os_call() {
        let err = allow_set_foreground_window(0).expect_err("pid 0 must fail");
        assert!(matches!(err, PlatformError::Validation(_)));
    }
}
