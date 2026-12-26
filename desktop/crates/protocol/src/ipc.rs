//! OS-native gRPC IPC client channel constructors and server incoming stream adapters.
//!
//! - Windows: named pipes with the cross-elevation security policy from
//!   `src/MyPowerTools.Ipc.Shared/MptNamedPipePolicy.cs` (protected DACL granting
//!   current user + local Administrators FullControl and Everyone ReadWrite without
//!   `FILE_CREATE_PIPE_INSTANCE`, plus Low mandatory integrity label `S:(ML;;NW;;;LW)`
//!   applied after creating the first instance).
//! - macOS / Unix: Unix domain sockets with owner-only (`0o600`) file permissions.
//!
//! TCP/HTTP URI addresses are explicitly rejected with no TCP fallback.

use anyhow::{Context, Result, anyhow};
use futures_core::Stream;
use hyper_util::rt::TokioIo;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tonic::transport::server::Connected;
use tonic::transport::{Channel, Endpoint, Uri};
use tower_service::Service;

/// Default Windows named pipe name for Runner HostControl (`IpcEndpoint.RunnerDefault`).
pub const DEFAULT_RUNNER_PIPE_NAME: &str = "mypowertools.runner.hostcontrol";

/// Default Unix socket filename for Runner HostControl (`IpcEndpoint.RunnerDefault`).
pub const DEFAULT_RUNNER_SOCKET_NAME: &str = "mypowertools.runner.hostcontrol.sock";

/// Default Windows named pipe name for ServiceManager (`IpcEndpoint.ServiceManagerDefault`).
/// Preserves the legacy spelling `"mypewertools"` for wire parity with existing .NET hosts.
pub const DEFAULT_SERVICE_MANAGER_PIPE_NAME: &str = "mypewertools.servicemanager.v1";

/// Default Unix socket filename for ServiceManager (`IpcEndpoint.ServiceManagerDefault`).
/// Preserves the legacy spelling `"mypewertools"` for wire parity with existing .NET hosts.
pub const DEFAULT_SERVICE_MANAGER_SOCKET_NAME: &str = "mypewertools.servicemanager.v1.sock";

/// Low mandatory integrity label SDDL applied to the first Windows named-pipe instance.
pub const LOW_INTEGRITY_LABEL_SDDL: &str = "S:(ML;;NW;;;LW)";

/// Default transport connect timeout (matches `IpcChannelFactory.cs`).
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Returns the platform-default Runner HostControl IPC endpoint address.
pub fn default_host_control_endpoint() -> String {
    #[cfg(windows)]
    {
        DEFAULT_RUNNER_PIPE_NAME.to_owned()
    }
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(DEFAULT_RUNNER_SOCKET_NAME)
            .to_string_lossy()
            .into_owned()
    }
}

/// Returns the platform-default ServiceManager IPC endpoint address.
pub fn default_service_manager_endpoint() -> String {
    #[cfg(windows)]
    {
        DEFAULT_SERVICE_MANAGER_PIPE_NAME.to_owned()
    }
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(DEFAULT_SERVICE_MANAGER_SOCKET_NAME)
            .to_string_lossy()
            .into_owned()
    }
}

/// Validates and normalizes an OS-native IPC endpoint address.
///
/// Rejects empty addresses, NUL bytes, and TCP/HTTP URI forms (`http://`, `https://`,
/// `tcp://`, `dns://`, `host:port`, etc.) so callers never fall back to TCP.
pub fn normalize_endpoint(address: &str) -> Result<String> {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("IPC endpoint address must not be empty"));
    }
    if trimmed.contains('\0') {
        return Err(anyhow!("IPC endpoint address must not contain NUL bytes"));
    }
    reject_tcp_address(trimmed)?;

    #[cfg(windows)]
    {
        let prefix = r"\\.\pipe\";
        if trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
            let name = &trimmed[prefix.len()..];
            if name.trim().is_empty() {
                return Err(anyhow!("Windows named pipe name must not be empty"));
            }
            Ok(format!(r"\\.\pipe\{name}"))
        } else {
            if trimmed.contains(':') {
                return Err(anyhow!(
                    "TCP or URI endpoint '{trimmed}' is not supported; use a Windows named pipe"
                ));
            }
            Ok(format!(r"\\.\pipe\{trimmed}"))
        }
    }

    #[cfg(unix)]
    {
        Ok(trimmed.to_owned())
    }
}

fn reject_tcp_address(address: &str) -> Result<()> {
    let lower = address.to_ascii_lowercase();
    for scheme in [
        "http://", "https://", "tcp://", "dns://", "unix://", "pipe://",
    ] {
        if lower.starts_with(scheme) {
            return Err(anyhow!(
                "URI scheme in '{address}' is not supported; pass a native OS IPC address (no TCP fallback)"
            ));
        }
    }

    if address.parse::<std::net::SocketAddr>().is_ok() {
        return Err(anyhow!(
            "TCP socket address '{address}' is not supported; no TCP fallback is allowed"
        ));
    }

    if let Some((host, port)) = address.rsplit_once(':')
        && !port.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
        && (host.is_empty() || !Path::new(address).is_absolute())
    {
        return Err(anyhow!(
            "TCP host:port address '{address}' is not supported; no TCP fallback is allowed"
        ));
    }

    Ok(())
}

/// Connection metadata attached to accepted OS-native IPC streams.
#[derive(Debug, Clone)]
pub struct IpcConnectInfo {
    /// Normalized endpoint address that accepted the connection.
    pub address: String,
}

/// Server-side accepted IPC stream implementing `AsyncRead`, `AsyncWrite`, and tonic's `Connected`.
pub struct IpcStream {
    #[cfg(windows)]
    inner: tokio::net::windows::named_pipe::NamedPipeServer,
    #[cfg(unix)]
    inner: tokio::net::UnixStream,
    address: String,
}

impl IpcStream {
    #[cfg(windows)]
    fn from_named_pipe(
        inner: tokio::net::windows::named_pipe::NamedPipeServer,
        address: String,
    ) -> Self {
        Self { inner, address }
    }

    #[cfg(unix)]
    fn from_unix_stream(inner: tokio::net::UnixStream, address: String) -> Self {
        Self { inner, address }
    }

    /// Returns the normalized endpoint address that accepted this stream.
    pub fn address(&self) -> &str {
        &self.address
    }
}

impl Connected for IpcStream {
    type ConnectInfo = IpcConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        IpcConnectInfo {
            address: self.address.clone(),
        }
    }
}

impl AsyncRead for IpcStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Connects a tonic `Channel` over the OS-native IPC transport with [`DEFAULT_CONNECT_TIMEOUT`].
pub async fn connect(address: &str) -> Result<Channel> {
    connect_with_timeout(address, DEFAULT_CONNECT_TIMEOUT).await
}

/// Connects a tonic `Channel` over the OS-native IPC transport with an explicit connect timeout.
pub async fn connect_with_timeout(address: &str, timeout: Duration) -> Result<Channel> {
    let normalized = normalize_endpoint(address)?;
    let connector = IpcConnector {
        address: normalized.clone(),
        timeout,
    };
    Endpoint::from_static("http://localhost")
        .connect_with_connector(connector)
        .await
        .with_context(|| format!("failed to connect to IPC endpoint '{normalized}'"))
}

/// Creates a tonic-compatible incoming stream bound to the OS-native IPC endpoint.
///
/// - On Windows, binds a named pipe with the shared cross-elevation security policy.
/// - On macOS/Unix, binds a Unix domain socket with owner-only permissions (`0o600`),
///   rejecting an actively listening socket while cleaning up stale socket files.
pub fn incoming(address: &str) -> Result<impl Stream<Item = io::Result<IpcStream>> + use<>> {
    let normalized = normalize_endpoint(address)?;

    #[cfg(windows)]
    {
        windows_impl::incoming_named_pipe(normalized)
    }

    #[cfg(unix)]
    {
        unix_impl::incoming_unix_socket(normalized)
    }
}

#[derive(Clone)]
struct IpcConnector {
    address: String,
    timeout: Duration,
}

#[cfg(windows)]
type ClientIo = TokioIo<tokio::net::windows::named_pipe::NamedPipeClient>;
#[cfg(unix)]
type ClientIo = TokioIo<tokio::net::UnixStream>;

impl Service<Uri> for IpcConnector {
    type Response = ClientIo;
    type Error = io::Error;
    type Future = Pin<Box<dyn std::future::Future<Output = io::Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _uri: Uri) -> Self::Future {
        let address = self.address.clone();
        let timeout = self.timeout;
        Box::pin(async move {
            #[cfg(windows)]
            {
                let client = windows_impl::connect_named_pipe(&address, timeout).await?;
                Ok(TokioIo::new(client))
            }
            #[cfg(unix)]
            {
                let stream = unix_impl::connect_unix_socket(&address, timeout).await?;
                Ok(TokioIo::new(stream))
            }
        })
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::{IpcStream, LOW_INTEGRITY_LABEL_SDDL};
    use anyhow::{Context, Result, anyhow};
    use core::ffi::c_void;
    use futures_core::Stream;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::pin::Pin;
    use std::task::{Context as TaskContext, Poll};
    use std::time::{Duration, Instant};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions,
    };

    const ERROR_PIPE_BUSY: i32 = 231;
    const SDDL_REVISION_1: u32 = 1;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const SE_KERNEL_OBJECT: i32 = 6;
    const LABEL_SECURITY_INFORMATION: u32 = 0x0000_0010;

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }

    struct LocalAllocGuard(*mut c_void);
    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: pointer was allocated by Win32 LocalAlloc/SDDL conversion APIs.
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    struct HandleGuard(*mut c_void);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: pointer is an owned process token handle opened by OpenProcessToken.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorSacl(
            security_descriptor: *mut c_void,
            sacl_present: *mut i32,
            sacl: *mut *mut c_void,
            sacl_defaulted: *mut i32,
        ) -> i32;
        fn SetSecurityInfo(
            handle: *mut c_void,
            object_type: i32,
            security_information: u32,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut c_void,
            sacl: *mut c_void,
        ) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    pub(super) async fn connect_named_pipe(
        address: &str,
        timeout: Duration,
    ) -> io::Result<NamedPipeClient> {
        let deadline = Instant::now() + timeout;
        let mut backoff = Duration::from_millis(5);
        loop {
            match ClientOptions::new().read(true).write(true).open(address) {
                Ok(client) => return Ok(client),
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "timed out connecting to named pipe '{address}' after {} ms",
                                timeout.as_millis()
                            ),
                        ));
                    }
                    let wait = backoff.min(deadline.saturating_duration_since(now));
                    tokio::time::sleep(wait).await;
                    backoff = (backoff * 2).min(Duration::from_millis(50));
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub(super) fn incoming_named_pipe(address: String) -> Result<NamedPipeIncoming> {
        let dacl_sddl = build_pipe_dacl_sddl()
            .context("failed to build Windows cross-elevation named-pipe DACL")?;
        let first = create_pipe_server(&address, &dacl_sddl, true)
            .with_context(|| format!("failed to create named pipe server '{address}'"))?;
        Ok(NamedPipeIncoming {
            address,
            dacl_sddl,
            current: Some(first),
            connect_fut: None,
        })
    }

    pub(super) struct NamedPipeIncoming {
        address: String,
        dacl_sddl: String,
        current: Option<NamedPipeServer>,
        connect_fut: Option<
            Pin<Box<dyn std::future::Future<Output = (NamedPipeServer, io::Result<()>)> + Send>>,
        >,
    }

    impl Stream for NamedPipeIncoming {
        type Item = io::Result<IpcStream>;

        fn poll_next(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<Option<Self::Item>> {
            loop {
                if let Some(fut) = self.connect_fut.as_mut() {
                    match fut.as_mut().poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready((connected, result)) => {
                            self.connect_fut = None;
                            // Keep `connected` alive while creating the replacement instance so
                            // Windows inherits the first instance's Low mandatory integrity label.
                            let next =
                                match create_pipe_server(&self.address, &self.dacl_sddl, false) {
                                    Ok(server) => server,
                                    Err(err) => return Poll::Ready(Some(Err(err))),
                                };
                            self.current = Some(next);
                            match result {
                                Ok(()) => {
                                    return Poll::Ready(Some(Ok(IpcStream::from_named_pipe(
                                        connected,
                                        self.address.clone(),
                                    ))));
                                }
                                Err(err) => return Poll::Ready(Some(Err(err))),
                            }
                        }
                    }
                }

                let Some(server) = self.current.take() else {
                    return Poll::Ready(None);
                };
                self.connect_fut = Some(Box::pin(async move {
                    let result = server.connect().await;
                    (server, result)
                }));
            }
        }
    }

    /// Creates a named-pipe server instance matching `MptNamedPipePolicy.CreateWindowsServer`.
    fn create_pipe_server(
        address: &str,
        dacl_sddl: &str,
        initialize_low_integrity_label: bool,
    ) -> io::Result<NamedPipeServer> {
        let wide_dacl = to_wide_nul(dacl_sddl);
        let mut sd: *mut c_void = core::ptr::null_mut();
        // SAFETY: `wide_dacl` is NUL-terminated UTF-16; `sd` receives a LocalAlloc'd descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide_dacl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                core::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _sd_guard = LocalAllocGuard(sd);

        let mut sa = SecurityAttributes {
            n_length: size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: sd,
            b_inherit_handle: 0,
        };

        let mut options = ServerOptions::new();
        options
            .access_inbound(true)
            .access_outbound(true)
            .pipe_mode(PipeMode::Byte)
            .reject_remote_clients(true)
            .first_pipe_instance(initialize_low_integrity_label);

        // SAFETY: `sa` points to a valid SECURITY_ATTRIBUTES and SECURITY_DESCRIPTOR for the
        // duration of `CreateNamedPipeW`, which copies the descriptor synchronously.
        let server = unsafe {
            options.create_with_security_attributes_raw(
                address,
                (&mut sa as *mut SecurityAttributes).cast::<c_void>(),
            )
        }?;

        if initialize_low_integrity_label {
            apply_low_integrity_label(server.as_raw_handle())?;
        }

        Ok(server)
    }

    /// Protected DACL granting current user + Administrators FullControl and Everyone ReadWrite
    /// (excluding `FILE_CREATE_PIPE_INSTANCE`). Low mandatory integrity label is applied after
    /// creation via `SetSecurityInfo` so `SeSecurityPrivilege` is not required.
    fn build_pipe_dacl_sddl() -> Result<String> {
        let user_sid = current_user_sid_string()?;
        Ok(format!(
            "D:P(A;;FA;;;{user_sid})(A;;FA;;;BA)(A;;0x0012019b;;;WD)"
        ))
    }

    fn current_user_sid_string() -> Result<String> {
        let mut raw_token: *mut c_void = core::ptr::null_mut();
        // SAFETY: `GetCurrentProcess()` returns the pseudo-handle; `raw_token` is closed by guard.
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
        if ok == 0 {
            return Err(io::Error::last_os_error()).context("OpenProcessToken failed");
        }
        let _token_guard = HandleGuard(raw_token);

        let mut needed: u32 = 0;
        // SAFETY: probing required buffer size with null output pointer.
        unsafe {
            GetTokenInformation(
                raw_token,
                TOKEN_USER_CLASS,
                core::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        if needed == 0 {
            return Err(io::Error::last_os_error())
                .context("GetTokenInformation size probe failed");
        }

        if (needed as usize) < size_of::<TokenUser>() {
            return Err(anyhow!(
                "GetTokenInformation returned truncated TOKEN_USER buffer ({needed} bytes)"
            ));
        }

        // Allocate pointer-aligned storage so casting to `*const TokenUser` is properly aligned.
        let word_count = (needed as usize).div_ceil(size_of::<usize>());
        let mut buf = vec![0usize; word_count];
        // SAFETY: `buf` is pointer-aligned and at least `needed` bytes long.
        let ok = unsafe {
            GetTokenInformation(
                raw_token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error()).context("GetTokenInformation failed");
        }

        // SAFETY: `buf` is aligned for `TokenUser` and initialized by GetTokenInformation(TokenUser).
        let sid = unsafe { (*buf.as_ptr().cast::<TokenUser>()).user.sid };
        if sid.is_null() {
            return Err(anyhow!("current process token returned a null user SID"));
        }

        let mut wide_sid: *mut u16 = core::ptr::null_mut();
        // SAFETY: `sid` points inside `buf` which stays alive for the call.
        let ok = unsafe { ConvertSidToStringSidW(sid, &mut wide_sid) };
        if ok == 0 || wide_sid.is_null() {
            return Err(io::Error::last_os_error()).context("ConvertSidToStringSidW failed");
        }
        let _sid_str_guard = LocalAllocGuard(wide_sid.cast::<c_void>());

        let mut len = 0usize;
        // SAFETY: Windows guarantees `wide_sid` is NUL-terminated.
        unsafe {
            while *wide_sid.add(len) != 0 {
                len += 1;
            }
            Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
                wide_sid, len,
            )))
        }
    }

    fn apply_low_integrity_label(pipe_handle: *mut c_void) -> io::Result<()> {
        let wide_label = to_wide_nul(LOW_INTEGRITY_LABEL_SDDL);
        let mut sd: *mut c_void = core::ptr::null_mut();
        // SAFETY: `wide_label` is NUL-terminated UTF-16; `sd` is freed by `_sd_guard`.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide_label.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                core::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _sd_guard = LocalAllocGuard(sd);

        let mut sacl_present: i32 = 0;
        let mut sacl: *mut c_void = core::ptr::null_mut();
        let mut sacl_defaulted: i32 = 0;
        // SAFETY: `sd` is a valid security descriptor owned by `_sd_guard`.
        let ok = unsafe {
            GetSecurityDescriptorSacl(sd, &mut sacl_present, &mut sacl, &mut sacl_defaulted)
        };
        if ok == 0 || sacl_present == 0 || sacl.is_null() {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `pipe_handle` is an open first-instance pipe handle with WRITE_OWNER
        // (overlapping FILE_FLAG_FIRST_PIPE_INSTANCE); `sacl` lives inside `_sd_guard`.
        let error = unsafe {
            SetSecurityInfo(
                pipe_handle,
                SE_KERNEL_OBJECT,
                LABEL_SECURITY_INFORMATION,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                sacl,
            )
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        Ok(())
    }

    fn to_wide_nul(value: &str) -> Vec<u16> {
        std::ffi::OsStr::new(value)
            .encode_wide()
            .chain(Some(0))
            .collect()
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::IpcStream;
    use anyhow::{Context, Result, anyhow};
    use futures_core::Stream;
    use std::io;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::task::{Context as TaskContext, Poll};
    use std::time::Duration;
    use tokio::net::{UnixListener, UnixStream};

    pub(super) async fn connect_unix_socket(
        address: &str,
        timeout: Duration,
    ) -> io::Result<UnixStream> {
        match tokio::time::timeout(timeout, UnixStream::connect(address)).await {
            Ok(result) => result,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "timed out connecting to unix socket '{address}' after {} ms",
                    timeout.as_millis()
                ),
            )),
        }
    }

    pub(super) fn incoming_unix_socket(address: String) -> Result<UnixIncoming> {
        let path = PathBuf::from(&address);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create parent directory '{}' for unix socket",
                    parent.display()
                )
            })?;
        }

        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if !meta.file_type().is_socket() {
                return Err(anyhow!(
                    "path '{}' already exists and is not a Unix domain socket",
                    path.display()
                ));
            }
            if is_socket_actively_listening(&path) {
                return Err(anyhow!(
                    "Unix domain socket '{}' already has an active listener",
                    path.display()
                ));
            }
            std::fs::remove_file(&path).with_context(|| {
                format!(
                    "failed to remove stale Unix domain socket '{}'",
                    path.display()
                )
            })?;
        }

        let listener = UnixListener::bind(&path)
            .with_context(|| format!("failed to bind Unix domain socket '{}'", path.display()))?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));

        Ok(UnixIncoming {
            address,
            listener,
            _cleanup: SocketCleanup(path),
        })
    }

    fn is_socket_actively_listening(path: &Path) -> bool {
        std::os::unix::net::UnixStream::connect(path).is_ok()
    }

    struct SocketCleanup(PathBuf);
    impl Drop for SocketCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    pub(super) struct UnixIncoming {
        address: String,
        listener: UnixListener,
        _cleanup: SocketCleanup,
    }

    impl Stream for UnixIncoming {
        type Item = io::Result<IpcStream>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
            match self.listener.poll_accept(cx) {
                Poll::Ready(Ok((stream, _))) => Poll::Ready(Some(Ok(IpcStream::from_unix_stream(
                    stream,
                    self.address.clone(),
                )))),
                Poll::Ready(Err(err)) => Poll::Ready(Some(Err(err))),
                Poll::Pending => Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_tcp_and_uri_addresses() {
        for bad in [
            "",
            "   ",
            "http://127.0.0.1:50051",
            "https://localhost:50051",
            "tcp://127.0.0.1:50051",
            "127.0.0.1:50051",
            "[::1]:50051",
            "localhost:50051",
            ":50051",
            "unix:///tmp/foo.sock",
            "pipe://foo",
        ] {
            assert!(
                normalize_endpoint(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn preserves_legacy_default_endpoint_names() {
        let host = default_host_control_endpoint();
        let service = default_service_manager_endpoint();
        #[cfg(windows)]
        {
            assert_eq!(host, "mypowertools.runner.hostcontrol");
            assert_eq!(service, "mypewertools.servicemanager.v1");
            assert_eq!(
                normalize_endpoint(DEFAULT_RUNNER_PIPE_NAME).unwrap(),
                r"\\.\pipe\mypowertools.runner.hostcontrol"
            );
            assert_eq!(
                normalize_endpoint(r"\\.\PIPE\custom.pipe").unwrap(),
                r"\\.\pipe\custom.pipe"
            );
        }
        #[cfg(unix)]
        {
            assert!(host.ends_with("mypowertools.runner.hostcontrol.sock"));
            assert!(service.ends_with("mypewertools.servicemanager.v1.sock"));
            assert_eq!(normalize_endpoint(&host).unwrap(), host);
        }
    }
}
