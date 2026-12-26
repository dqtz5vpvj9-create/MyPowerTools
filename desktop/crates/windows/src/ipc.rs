//! Cross-elevation Win32 named-pipe policy and overlapped I/O helpers.
//!
//! Mirrors `src/MyPowerTools.Ipc.Shared/MptNamedPipePolicy.cs`:
//! - Protected DACL granting `FullControl` (`FA`) to the current user SID and Builtin
//!   Administrators (`BA`), and `FILE_GENERIC_READ | FILE_GENERIC_WRITE` (`0x12019f`) to
//!   World/Everyone (`WD`).
//! - Low mandatory integrity label `S:(ML;;NW;;;LW)` applied to the **first** pipe instance
//!   after creation via `SetSecurityInfo` (so `SeSecurityPrivilege` is not required).
//! - Subsequent instances inherit the label and omit `WRITE_OWNER`/`FILE_FLAG_FIRST_PIPE_INSTANCE`
//!   (`0x0008_0000`) because those bits overlap in Win32.
//! - Overlapped I/O with explicit deadlines and `CancelIoEx` teardown so kernel buffers never
//!   outlive their Rust stack frame.

use crate::error::PlatformError;
use crate::wide::has_interior_nul;

/// SDDL string for the Low mandatory integrity label applied to the first pipe instance.
pub const LOW_INTEGRITY_LABEL_SDDL: &str = "S:(ML;;NW;;;LW)";

/// Standard Windows named-pipe namespace prefix.
pub const PIPE_PREFIX: &str = r"\\.\pipe\";

/// Access mask matching `PipeAccessRights.ReadWrite` (`FILE_GENERIC_READ | FILE_GENERIC_WRITE`).
pub const PIPE_WORLD_READ_WRITE_MASK: u32 = 0x0012_019F;

/// Builds the full `\\.\pipe\<name>` path after rejecting invalid pipe names.
pub fn format_pipe_path(pipe_name: &str) -> Result<String, PlatformError> {
    let trimmed = pipe_name.trim();
    if trimmed.is_empty() {
        return Err(PlatformError::Validation(
            "Named pipe name must not be empty.".to_owned(),
        ));
    }
    if has_interior_nul(trimmed) || trimmed.contains('\\') || trimmed.contains('/') {
        return Err(PlatformError::Validation(
            "Named pipe name must not contain path separators or NUL characters.".to_owned(),
        ));
    }
    Ok(format!("{PIPE_PREFIX}{trimmed}"))
}

/// Validates a Windows SID string (`S-1-...`) before embedding it in an SDDL policy.
pub fn validate_sid_string(sid: &str) -> Result<(), PlatformError> {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return Err(PlatformError::Validation(format!(
            "Invalid Windows SID '{sid}'."
        )));
    };
    if rest.is_empty()
        || !rest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
        || rest.starts_with('-')
        || rest.ends_with('-')
        || rest.contains("--")
    {
        return Err(PlatformError::Validation(format!(
            "Invalid Windows SID '{sid}'."
        )));
    }
    Ok(())
}

/// Builds the protected cross-elevation DACL SDDL matching `MptNamedPipePolicy.CreatePipeSecurity`.
pub fn build_cross_elevation_dacl_sddl(current_user_sid: &str) -> Result<String, PlatformError> {
    validate_sid_string(current_user_sid)?;
    Ok(format!(
        "D:P(A;;FA;;;{current_user_sid})(A;;FA;;;BA)(A;;0x{PIPE_WORLD_READ_WRITE_MASK:x};;;WD)"
    ))
}

/// Enforces the constraints documented by `MptNamedPipePolicy.CreateAdditionalServer`.
pub fn validate_additional_instance_options(
    max_instances: u32,
    first_pipe_instance: bool,
) -> Result<(), PlatformError> {
    if first_pipe_instance {
        return Err(PlatformError::Validation(
            "An additional pipe instance cannot set FILE_FLAG_FIRST_PIPE_INSTANCE.".to_owned(),
        ));
    }
    if max_instances <= 1 {
        return Err(PlatformError::Validation(
            "Additional pipe instances require max_instances > 1.".to_owned(),
        ));
    }
    Ok(())
}

/// Outcome of waiting for a client connection on a named-pipe server handle.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcceptOutcome {
    Connected,
    Shutdown,
}

/// RAII wrapper around a Win32 kernel `HANDLE`.
#[cfg(windows)]
pub struct OwnedHandle(pub(crate) windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl OwnedHandle {
    pub fn as_raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0
    }
}

// SAFETY: Win32 kernel handles (events, pipes, mutexes, tokens) are process-wide kernel objects
// safe to transfer and close from any thread. Callers still synchronize concurrent I/O on pipes.
#[cfg(windows)]
unsafe impl Send for OwnedHandle {}
#[cfg(windows)]
unsafe impl Sync for OwnedHandle {}

#[cfg(windows)]
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

/// Creates a manual-reset Win32 event suitable for overlapped I/O or shutdown signaling.
#[cfg(windows)]
pub(crate) fn create_manual_reset_event() -> Result<OwnedHandle, PlatformError> {
    use std::ptr;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::CreateEventW;

    let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if handle.is_null() {
        return Err(PlatformError::os("CreateEventW", unsafe { GetLastError() }));
    }
    Ok(OwnedHandle(handle))
}

/// Signals a manual-reset Win32 event.
#[cfg(windows)]
pub(crate) fn signal_event(event: &OwnedHandle) {
    unsafe {
        windows_sys::Win32::System::Threading::SetEvent(event.0);
    }
}

/// Overlapped Win32 named-pipe handle with deadline-bounded read/write/accept operations.
#[cfg(windows)]
pub struct OwnedPipeStream {
    handle: OwnedHandle,
    io_event: OwnedHandle,
}

#[cfg(windows)]
impl OwnedPipeStream {
    fn new(handle: OwnedHandle) -> Result<Self, PlatformError> {
        let io_event = create_manual_reset_event()?;
        Ok(Self { handle, io_event })
    }

    /// Returns the raw Win32 pipe `HANDLE`.
    pub fn as_raw_handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.handle.as_raw()
    }

    /// Returns the server process ID for a client-side pipe connection.
    pub fn server_process_id(&self) -> Result<u32, PlatformError> {
        let mut pid = 0u32;
        let ok = unsafe {
            windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(
                self.handle.0,
                &mut pid,
            )
        };
        if ok == 0 {
            return Err(PlatformError::os("GetNamedPipeServerProcessId", unsafe {
                windows_sys::Win32::Foundation::GetLastError()
            }));
        }
        Ok(pid)
    }

    /// Returns the client process ID for a server-side pipe connection.
    pub fn client_process_id(&self) -> Result<u32, PlatformError> {
        let mut pid = 0u32;
        let ok = unsafe {
            windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(
                self.handle.0,
                &mut pid,
            )
        };
        if ok == 0 {
            return Err(PlatformError::os("GetNamedPipeClientProcessId", unsafe {
                windows_sys::Win32::Foundation::GetLastError()
            }));
        }
        Ok(pid)
    }

    /// Waits for an incoming client connection or `shutdown_event`.
    pub(crate) fn accept_connection(
        &self,
        shutdown_event: &OwnedHandle,
    ) -> Result<AcceptOutcome, PlatformError> {
        use std::mem::zeroed;
        use windows_sys::Win32::Foundation::{
            ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;
        use windows_sys::Win32::System::Pipes::ConnectNamedPipe;
        use windows_sys::Win32::System::Threading::ResetEvent;

        unsafe {
            ResetEvent(self.io_event.0);
        }
        let mut overlapped: OVERLAPPED = unsafe { zeroed() };
        overlapped.hEvent = self.io_event.0;

        let ok = unsafe { ConnectNamedPipe(self.handle.0, &mut overlapped) };
        if ok != 0 {
            return Ok(AcceptOutcome::Connected);
        }

        let err = unsafe { GetLastError() };
        if err == ERROR_PIPE_CONNECTED {
            return Ok(AcceptOutcome::Connected);
        }
        if err != ERROR_IO_PENDING {
            return Err(PlatformError::os("ConnectNamedPipe", err));
        }

        match wait_overlapped(
            self.handle.0,
            &mut overlapped,
            self.io_event.0,
            None,
            Some(shutdown_event.0),
            "ConnectNamedPipe",
        ) {
            Ok(_) => Ok(AcceptOutcome::Connected),
            Err(PlatformError::Closed(_)) => Ok(AcceptOutcome::Shutdown),
            Err(other) => Err(other),
        }
    }

    /// Disconnects the current client session from a server-side pipe handle.
    pub fn disconnect(&self) {
        unsafe {
            windows_sys::Win32::System::Pipes::DisconnectNamedPipe(self.handle.0);
        }
    }

    /// Reads exactly `buf.len()` bytes before `deadline` or returns an error.
    pub fn read_exact_timeout(
        &self,
        buf: &mut [u8],
        deadline: std::time::Instant,
        shutdown_event: Option<&OwnedHandle>,
    ) -> Result<(), PlatformError> {
        use std::mem::zeroed;
        use windows_sys::Win32::Foundation::{
            ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_MORE_DATA, GetLastError,
        };
        use windows_sys::Win32::Storage::FileSystem::ReadFile;
        use windows_sys::Win32::System::IO::OVERLAPPED;
        use windows_sys::Win32::System::Threading::ResetEvent;

        let shutdown_raw = shutdown_event.map(OwnedHandle::as_raw);
        let mut offset = 0usize;
        while offset < buf.len() {
            let chunk = &mut buf[offset..];
            let chunk_len = u32::try_from(chunk.len()).unwrap_or(u32::MAX);

            unsafe {
                ResetEvent(self.io_event.0);
            }
            let mut overlapped: OVERLAPPED = unsafe { zeroed() };
            overlapped.hEvent = self.io_event.0;
            let mut immediate_read = 0u32;

            let ok = unsafe {
                ReadFile(
                    self.handle.0,
                    chunk.as_mut_ptr(),
                    chunk_len,
                    &mut immediate_read,
                    &mut overlapped,
                )
            };

            let read = if ok != 0 {
                immediate_read
            } else {
                let err = unsafe { GetLastError() };
                if err == ERROR_MORE_DATA {
                    immediate_read
                } else if err == ERROR_IO_PENDING {
                    wait_overlapped(
                        self.handle.0,
                        &mut overlapped,
                        self.io_event.0,
                        Some(deadline),
                        shutdown_raw,
                        "ReadFile",
                    )?
                } else if err == ERROR_BROKEN_PIPE {
                    return Err(PlatformError::Closed("Named pipe peer closed."));
                } else {
                    return Err(PlatformError::os("ReadFile", err));
                }
            };

            if read == 0 {
                return Err(PlatformError::Closed("Unexpected EOF on named pipe."));
            }
            offset += read as usize;
        }
        Ok(())
    }

    /// Writes all bytes in `buf` before `deadline` or returns an error.
    pub fn write_all_timeout(
        &self,
        buf: &[u8],
        deadline: std::time::Instant,
        shutdown_event: Option<&OwnedHandle>,
    ) -> Result<(), PlatformError> {
        use std::mem::zeroed;
        use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, GetLastError};
        use windows_sys::Win32::Storage::FileSystem::WriteFile;
        use windows_sys::Win32::System::IO::OVERLAPPED;
        use windows_sys::Win32::System::Threading::ResetEvent;

        let shutdown_raw = shutdown_event.map(OwnedHandle::as_raw);
        let mut offset = 0usize;
        while offset < buf.len() {
            let chunk = &buf[offset..];
            let chunk_len = u32::try_from(chunk.len()).unwrap_or(u32::MAX);

            unsafe {
                ResetEvent(self.io_event.0);
            }
            let mut overlapped: OVERLAPPED = unsafe { zeroed() };
            overlapped.hEvent = self.io_event.0;
            let mut immediate_written = 0u32;

            let ok = unsafe {
                WriteFile(
                    self.handle.0,
                    chunk.as_ptr(),
                    chunk_len,
                    &mut immediate_written,
                    &mut overlapped,
                )
            };

            let written = if ok != 0 {
                immediate_written
            } else {
                let err = unsafe { GetLastError() };
                if err == ERROR_IO_PENDING {
                    wait_overlapped(
                        self.handle.0,
                        &mut overlapped,
                        self.io_event.0,
                        Some(deadline),
                        shutdown_raw,
                        "WriteFile",
                    )?
                } else {
                    return Err(PlatformError::os("WriteFile", err));
                }
            };

            if written == 0 {
                return Err(PlatformError::Closed("Named pipe accepted 0 bytes."));
            }
            offset += written as usize;
        }
        Ok(())
    }

    /// Flushes buffered writes to the named pipe peer.
    pub fn flush(&self) -> Result<(), PlatformError> {
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::FlushFileBuffers(self.handle.0) };
        if ok == 0 {
            return Err(PlatformError::os("FlushFileBuffers", unsafe {
                windows_sys::Win32::Foundation::GetLastError()
            }));
        }
        Ok(())
    }
}

#[cfg(windows)]
fn wait_overlapped(
    pipe: windows_sys::Win32::Foundation::HANDLE,
    overlapped: &mut windows_sys::Win32::System::IO::OVERLAPPED,
    io_event: windows_sys::Win32::Foundation::HANDLE,
    deadline: Option<std::time::Instant>,
    shutdown_event: Option<windows_sys::Win32::Foundation::HANDLE>,
    op: &'static str,
) -> Result<u32, PlatformError> {
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_MORE_DATA, GetLastError, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult};
    use windows_sys::Win32::System::Threading::{
        INFINITE, WaitForMultipleObjects, WaitForSingleObject,
    };

    let timeout_ms = match deadline {
        Some(dl) => match dl.checked_duration_since(Instant::now()) {
            Some(rem) => rem.as_millis().min((INFINITE - 1) as u128) as u32,
            None => {
                let mut transferred = 0u32;
                unsafe {
                    CancelIoEx(pipe, overlapped);
                    GetOverlappedResult(pipe, overlapped, &mut transferred, 1);
                }
                return Err(PlatformError::Timeout("Named pipe I/O timed out."));
            }
        },
        None => INFINITE,
    };

    let wait_result = if let Some(shutdown) = shutdown_event {
        let handles = [io_event, shutdown];
        unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) }
    } else {
        unsafe { WaitForSingleObject(io_event, timeout_ms) }
    };

    if wait_result == WAIT_OBJECT_0 {
        let mut transferred = 0u32;
        let ok = unsafe { GetOverlappedResult(pipe, overlapped, &mut transferred, 0) };
        if ok != 0 {
            return Ok(transferred);
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_MORE_DATA {
            return Ok(transferred);
        }
        if op == "ReadFile" && err == ERROR_BROKEN_PIPE {
            return Err(PlatformError::Closed("Named pipe peer closed."));
        }
        return Err(PlatformError::os(op, err));
    }

    // Timeout, shutdown, or wait failure: cancel and synchronously drain GetOverlappedResult so
    // the kernel releases its pointer to `overlapped` and the caller's buffer before we return.
    let mut transferred = 0u32;
    let drain_ok = unsafe {
        CancelIoEx(pipe, overlapped);
        GetOverlappedResult(pipe, overlapped, &mut transferred, 1)
    };
    let drain_err = if drain_ok == 0 {
        unsafe { GetLastError() }
    } else {
        0
    };

    if wait_result == WAIT_OBJECT_0 + 1 {
        return Err(PlatformError::Closed("Named pipe shutdown requested."));
    }
    if wait_result == WAIT_TIMEOUT {
        return Err(PlatformError::Timeout("Named pipe I/O timed out."));
    }
    if wait_result == WAIT_FAILED {
        return Err(PlatformError::os("WaitForMultipleObjects", unsafe {
            GetLastError()
        }));
    }
    if drain_ok != 0 || drain_err == ERROR_MORE_DATA {
        return Ok(transferred);
    }
    if op == "ReadFile" && drain_err == ERROR_BROKEN_PIPE {
        return Err(PlatformError::Closed("Named pipe peer closed."));
    }
    Err(PlatformError::os(op, drain_err))
}

/// Returns the SID string (e.g. `S-1-5-21-...`) of the current process token user.
#[cfg(windows)]
pub fn current_user_sid() -> Result<String, PlatformError> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        ERROR_INSUFFICIENT_BUFFER, GetLastError, HLOCAL, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use crate::wide::from_wide_slice;

    let mut token = ptr::null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(PlatformError::os("OpenProcessToken", unsafe {
            GetLastError()
        }));
    }
    let token = OwnedHandle(token);

    let mut needed = 0u32;
    let first_ok =
        unsafe { GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut needed) };
    if first_ok == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER || needed == 0 {
            return Err(PlatformError::os("GetTokenInformation", err));
        }
    }

    // u64 backing guarantees alignment for TOKEN_USER.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(PlatformError::os("GetTokenInformation", unsafe {
            GetLastError()
        }));
    }

    let token_user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_ptr = ptr::null_mut();
    let ok = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr) };
    if ok == 0 || sid_ptr.is_null() {
        return Err(PlatformError::os("ConvertSidToStringSidW", unsafe {
            GetLastError()
        }));
    }

    // Walk until NUL terminator and decode safely.
    let mut len = 0usize;
    unsafe {
        while *sid_ptr.add(len) != 0 {
            len += 1;
        }
    }
    let sid = from_wide_slice(unsafe { std::slice::from_raw_parts(sid_ptr, len) });
    unsafe {
        LocalFree(sid_ptr as HLOCAL);
    }
    Ok(sid)
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn current_user_sid() -> Result<String, PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows SID lookup requires Windows.",
    ))
}

/// Creates a server named pipe using the shared cross-elevation security descriptor.
///
/// Pass `initialize_low_integrity_label = true` for the first instance of a pipe name so that
/// the Low mandatory integrity label (`S:(ML;;NW;;;LW)`) is applied. Subsequent concurrent
/// instances must pass `false` and `max_instances > 1`.
#[cfg(windows)]
pub fn create_cross_elevation_pipe_server(
    pipe_name: &str,
    max_instances: u32,
    initialize_low_integrity_label: bool,
) -> Result<OwnedPipeStream, PlatformError> {
    use std::mem::size_of;
    use std::ptr;
    use windows_sys::Win32::Foundation::{GetLastError, HLOCAL, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use crate::wide::to_wide_null;

    let path = format_pipe_path(pipe_name)?;
    if !initialize_low_integrity_label {
        validate_additional_instance_options(max_instances, false)?;
    }

    let user_sid = current_user_sid()?;
    let dacl_sddl = build_cross_elevation_dacl_sddl(&user_sid)?;
    let dacl_sddl_wide = to_wide_null(&dacl_sddl);

    let mut security_descriptor = ptr::null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            dacl_sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut security_descriptor,
            ptr::null_mut(),
        )
    };
    if ok == 0 || security_descriptor.is_null() {
        return Err(PlatformError::os(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW(DACL)",
            unsafe { GetLastError() },
        ));
    }

    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: security_descriptor,
        bInheritHandle: 0,
    };

    // FILE_FLAG_FIRST_PIPE_INSTANCE shares bit 0x0008_0000 with WRITE_OWNER, matching
    // MptNamedPipePolicy.cs so SetSecurityInfo can apply the Low mandatory integrity label on the
    // first instance without requiring SeSecurityPrivilege.
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if initialize_low_integrity_label {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let effective_max = if max_instances == 0 {
        PIPE_UNLIMITED_INSTANCES
    } else {
        max_instances
    };
    let path_wide = to_wide_null(&path);

    let handle = unsafe {
        CreateNamedPipeW(
            path_wide.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            effective_max,
            64 * 1024,
            64 * 1024,
            0,
            &sa,
        )
    };
    let create_err = if handle == INVALID_HANDLE_VALUE {
        unsafe { GetLastError() }
    } else {
        0
    };
    unsafe {
        LocalFree(security_descriptor as HLOCAL);
    }

    if handle == INVALID_HANDLE_VALUE {
        return Err(PlatformError::os("CreateNamedPipeW", create_err));
    }

    let owned = OwnedHandle(handle);
    if initialize_low_integrity_label {
        apply_low_integrity_label(&owned)?;
    }
    OwnedPipeStream::new(owned)
}

#[cfg(windows)]
fn apply_low_integrity_label(handle: &OwnedHandle) -> Result<(), PlatformError> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GetLastError, HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_KERNEL_OBJECT,
        SetSecurityInfo,
    };
    use windows_sys::Win32::Security::{GetSecurityDescriptorSacl, LABEL_SECURITY_INFORMATION};
    use crate::wide::to_wide_null;

    let label_wide = to_wide_null(LOW_INTEGRITY_LABEL_SDDL);
    let mut sd = ptr::null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            label_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        return Err(PlatformError::os(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW(ML)",
            unsafe { GetLastError() },
        ));
    }

    let result = (|| {
        let mut sacl_present = 0i32;
        let mut sacl = ptr::null_mut();
        let mut sacl_defaulted = 0i32;
        let ok = unsafe {
            GetSecurityDescriptorSacl(sd, &mut sacl_present, &mut sacl, &mut sacl_defaulted)
        };
        if ok == 0 || sacl_present == 0 || sacl.is_null() {
            return Err(PlatformError::os("GetSecurityDescriptorSacl", unsafe {
                GetLastError()
            }));
        }

        let err = unsafe {
            SetSecurityInfo(
                handle.0,
                SE_KERNEL_OBJECT,
                LABEL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                sacl,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(PlatformError::os("SetSecurityInfo(LowIntegrity)", err));
        }
        Ok(())
    })();

    unsafe {
        LocalFree(sd as HLOCAL);
    }
    result
}

/// Connects to an existing local named pipe using overlapped I/O (`FILE_FLAG_OVERLAPPED`).
#[cfg(windows)]
pub fn connect_pipe_client(
    pipe_name: &str,
    timeout: std::time::Duration,
) -> Result<OwnedPipeStream, PlatformError> {
    use std::ptr;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, GetLastError,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    };
    use crate::wide::to_wide_null;

    let path = format_pipe_path(pipe_name)?;
    let path_wide = to_wide_null(&path);
    let deadline = Instant::now() + timeout;

    loop {
        let handle = unsafe {
            CreateFileW(
                path_wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return OwnedPipeStream::new(OwnedHandle(handle));
        }

        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND {
            return Err(PlatformError::os("CreateFileW(pipe-absent)", err));
        }
        if err == ERROR_PIPE_BUSY {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(PlatformError::Timeout("Named pipe remained busy."));
            };
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
            continue;
        }
        return Err(PlatformError::os("CreateFileW", err));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_pipe_path_validates_name() {
        assert_eq!(
            format_pipe_path("MyPowerTools.ShellActivation").unwrap(),
            r"\\.\pipe\MyPowerTools.ShellActivation"
        );
        assert!(format_pipe_path("").is_err());
        assert!(format_pipe_path("   ").is_err());
        assert!(format_pipe_path(r"a\b").is_err());
        assert!(format_pipe_path("a/b").is_err());
        assert!(format_pipe_path("a\0b").is_err());
    }

    #[test]
    fn cross_elevation_dacl_sddl_matches_mpt_policy() {
        let sddl = build_cross_elevation_dacl_sddl("S-1-5-21-1000-2000-3000-1001")
            .expect("valid SID builds SDDL");
        assert_eq!(
            sddl,
            "D:P(A;;FA;;;S-1-5-21-1000-2000-3000-1001)(A;;FA;;;BA)(A;;0x12019f;;;WD)"
        );
        assert_eq!(LOW_INTEGRITY_LABEL_SDDL, "S:(ML;;NW;;;LW)");
    }

    #[test]
    fn sid_and_additional_instance_validation_reject_invalid_inputs() {
        assert!(validate_sid_string("S-1-5-18").is_ok());
        assert!(validate_sid_string("BAD").is_err());
        assert!(validate_sid_string("S-1-5--18").is_err());
        assert!(validate_sid_string("S-1-5-18;X").is_err());

        assert!(validate_additional_instance_options(2, false).is_ok());
        assert!(validate_additional_instance_options(2, true).is_err());
        assert!(validate_additional_instance_options(1, false).is_err());
    }
}
