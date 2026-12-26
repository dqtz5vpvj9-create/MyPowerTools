//! Protocol activation, single-instance lock, and `ShellActivation` named-pipe compatibility.
//!
//! Matches:
//! - `src/MyPowerTools.Abstractions/ToolActivationContracts.cs`
//! - `src/MyPowerTools.Shell.Avalonia/Services/ShellActivationService.cs`
//! - `src/MyPowerTools.App/Program.cs`
//!
//! Wire format on `\\.\pipe\MyPowerTools.ShellActivation`:
//! 1. Client connects with overlapped I/O and calls `AllowSetForegroundWindow(server_pid)`.
//! 2. Client sends a 4-byte little-endian `i32` length (`1..=65536`), followed by that many UTF-8
//!    JSON bytes encoding [`ShellActivationRequest`] in PascalCase.
//! 3. Server validates and deserializes the payload, immediately replies with a single byte
//!    `0x06` (`ACTIVATION_ACKNOWLEDGED`), and only then dispatches the request to its callback.

use std::io::{Read, Write};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::{Arc, Mutex, mpsc};
#[cfg(not(windows))]
use std::sync::Mutex;
#[cfg(windows)]
use std::thread::JoinHandle;
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::error::PlatformError;

pub const SURFACE_ACTIVATION_ARG: &str = "--surface-activation";
pub const PRODUCT_SCHEME: &str = "mypowertools";
pub const PRODUCT_ACTIVATION_HOST: &str = "activate";
pub const SHELL_ACTIVATION_PIPE_NAME: &str = "MyPowerTools.ShellActivation";
pub const SHELL_MUTEX_NAME: &str = r"Local\MyPowerTools.Shell";

pub const MAX_IDENTIFIER_LEN: usize = 128;
pub const MAX_ACTIVATION_URI_LEN: usize = 16 * 1024;
pub const MAX_TOOL_PAYLOAD_LEN: usize = 24 * 1024;
pub const MAX_ACTIVATION_FRAME_LEN: usize = 64 * 1024;
pub const ACTIVATION_ACKNOWLEDGED: u8 = 0x06;

pub const FAST_CONNECT_TIMEOUT: Duration = Duration::from_millis(40);
pub const FAST_ACK_TIMEOUT: Duration = Duration::from_millis(250);
#[cfg_attr(not(windows), allow(dead_code))]
const REQUEST_RECEIVE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg_attr(not(windows), allow(dead_code))]
const ACK_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg_attr(not(windows), allow(dead_code))]
const LISTENER_RETRY_DELAY: Duration = Duration::from_millis(100);

/// External activation targeting one dynamically loaded tool surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolActivationRequest {
    #[serde(rename = "ToolId")]
    pub tool_id: String,
    #[serde(rename = "RouteId", default)]
    pub route_id: String,
    #[serde(rename = "ActivationUri")]
    pub activation_uri: String,
    #[serde(rename = "SuppressShellWindow", default)]
    pub suppress_shell_window: bool,
}

/// Envelope sent across `MyPowerTools.ShellActivation` to an already-running instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellActivationRequest {
    #[serde(rename = "ToolActivation", default)]
    pub tool_activation: Option<ToolActivationRequest>,
    #[serde(rename = "ShowShell", default = "default_true")]
    pub show_shell: bool,
    #[serde(rename = "ShutdownShell", default)]
    pub shutdown_shell: bool,
}

fn default_true() -> bool {
    true
}

impl ShellActivationRequest {
    /// Brings the main Shell window to the foreground.
    pub fn focus_shell() -> Self {
        Self {
            tool_activation: None,
            show_shell: true,
            shutdown_shell: false,
        }
    }

    /// Prewarms a hidden resident Shell instance.
    pub fn prewarm_shell() -> Self {
        Self {
            tool_activation: None,
            show_shell: false,
            shutdown_shell: false,
        }
    }

    /// Requests graceful shutdown of the resident Shell instance.
    pub fn shutdown() -> Self {
        Self {
            tool_activation: None,
            show_shell: false,
            shutdown_shell: true,
        }
    }

    /// Wraps a tool surface activation, honoring `suppress_shell_window`.
    pub fn for_tool(activation: ToolActivationRequest) -> Self {
        let show_shell = !activation.suppress_shell_window;
        Self {
            tool_activation: Some(activation),
            show_shell,
            shutdown_shell: false,
        }
    }
}

fn is_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_IDENTIFIER_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_valid_absolute_uri(value: &str) -> bool {
    if value.is_empty()
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_ascii_control())
    {
        return false;
    }
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    if scheme.is_empty() || rest.is_empty() {
        return false;
    }
    let mut scheme_bytes = scheme.bytes();
    let Some(first) = scheme_bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic()
        || !scheme_bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return false;
    }
    if let Some(after_slashes) = rest.strip_prefix("//") {
        let authority = after_slashes
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("");
        return !authority.is_empty();
    }
    true
}

fn normalize_tool_activation(request: ToolActivationRequest) -> Option<ToolActivationRequest> {
    let tool_id = request.tool_id.trim().to_owned();
    let route_id = request.route_id.trim().to_owned();
    let activation_uri = request.activation_uri.trim().trim_matches('"').to_owned();

    if !is_identifier(&tool_id)
        || (!route_id.is_empty() && !is_identifier(&route_id))
        || activation_uri.is_empty()
        || activation_uri.encode_utf16().count() > MAX_ACTIVATION_URI_LEN
        || !is_valid_absolute_uri(&activation_uri)
    {
        return None;
    }

    Some(ToolActivationRequest {
        tool_id,
        route_id,
        activation_uri,
        suppress_shell_window: request.suppress_shell_window,
    })
}

/// Validates and serializes a [`ToolActivationRequest`] to compact PascalCase JSON.
pub fn serialize_tool_activation(request: &ToolActivationRequest) -> Result<String, PlatformError> {
    let normalized = normalize_tool_activation(request.clone()).ok_or_else(|| {
        PlatformError::Validation("The tool activation request is invalid.".to_owned())
    })?;
    serde_json::to_string(&normalized)
        .map_err(|err| PlatformError::Protocol(format!("Failed to serialize tool activation: {err}")))
}

/// Deserializes and validates a `--surface-activation` JSON payload.
pub fn deserialize_tool_activation(payload: &str) -> Option<ToolActivationRequest> {
    let trimmed = payload.trim();
    let utf16_len = trimmed.encode_utf16().count();
    if utf16_len == 0 || utf16_len > MAX_TOOL_PAYLOAD_LEN {
        return None;
    }
    let parsed: ToolActivationRequest = serde_json::from_str(trimmed).ok()?;
    normalize_tool_activation(parsed)
}

fn strip_surface_activation_eq(value: &str) -> Option<&str> {
    let prefix_len = SURFACE_ACTIVATION_ARG.len();
    let prefix = value.get(..prefix_len)?;
    if !prefix.eq_ignore_ascii_case(SURFACE_ACTIVATION_ARG) {
        return None;
    }
    let rest = value.get(prefix_len..)?;
    let payload = rest.strip_prefix('=')?;
    (!payload.is_empty()).then_some(payload)
}

/// Extracts a [`ToolActivationRequest`] from command-line arguments (`--surface-activation <json>`
/// or `--surface-activation=<json>`).
pub fn parse_tool_activation_args(args: &[String]) -> Option<ToolActivationRequest> {
    let mut index = 0usize;
    while index < args.len() {
        let value = args[index].trim();
        if value.eq_ignore_ascii_case(SURFACE_ACTIVATION_ARG) {
            return args
                .get(index + 1)
                .and_then(|next| deserialize_tool_activation(next));
        }
        if let Some(payload) = strip_surface_activation_eq(value) {
            return deserialize_tool_activation(payload);
        }
        index += 1;
    }
    None
}

/// Builds a `mypowertools://activate?payload=...` product activation URI.
pub fn create_product_activation_uri(
    request: &ToolActivationRequest,
) -> Result<String, PlatformError> {
    let payload = percent_encode(&serialize_tool_activation(request)?);
    Ok(format!(
        "{PRODUCT_SCHEME}://{PRODUCT_ACTIVATION_HOST}?payload={payload}"
    ))
}

/// Parses a `mypowertools://activate?payload=...` URI back into a [`ToolActivationRequest`].
pub fn parse_product_activation_uri(value: &str) -> Option<ToolActivationRequest> {
    let cleaned = value.trim().trim_matches('"');
    let (scheme, rest) = cleaned.split_once("://")?;
    if !scheme.eq_ignore_ascii_case(PRODUCT_SCHEME) {
        return None;
    }
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (authority_and_path, query) = without_fragment.split_once('?')?;
    let host = authority_and_path.split('/').next().unwrap_or("");
    if !host.eq_ignore_ascii_case(PRODUCT_ACTIVATION_HOST) {
        return None;
    }

    for component in query.split('&').filter(|part| !part.is_empty()) {
        if let Some((key, raw_val)) = component.split_once('=') {
            if key.eq_ignore_ascii_case("payload") {
                let decoded = percent_decode(raw_val)?;
                return deserialize_tool_activation(&decoded);
            }
        }
    }
    None
}

/// Converts a bare `mypowertools://activate?payload=...` CLI argument into the canonical
/// `--surface-activation <json>` envelope (matches `MyPowerTools.App/Program.cs`).
pub fn normalize_activation_args(args: &[String]) -> Vec<String> {
    if parse_tool_activation_args(args).is_some() {
        return args.to_vec();
    }
    for (index, arg) in args.iter().enumerate() {
        if let Some(activation) = parse_product_activation_uri(arg) {
            if let Ok(serialized) = serialize_tool_activation(&activation) {
                let mut normalized: Vec<String> = args
                    .iter()
                    .enumerate()
                    .filter_map(|(i, item)| (i != index).then(|| item.clone()))
                    .collect();
                normalized.push(SURFACE_ACTIVATION_ARG.to_owned());
                normalized.push(serialized);
                return normalized;
            }
        }
    }
    args.to_vec()
}

/// Reports whether a launch may take the fast-activation pipe path to an existing Shell
/// (matches `MyPowerTools.App/Program.cs` `CanUseFastActivation`).
pub fn can_use_fast_activation(
    args: &[String],
    tool_activation: Option<&ToolActivationRequest>,
) -> bool {
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg.eq_ignore_ascii_case("--modules") || arg.eq_ignore_ascii_case("--data-root") {
            index += 1;
            if index >= args.len() {
                return false;
            }
            index += 1;
            continue;
        }
        if tool_activation.is_some() && arg.eq_ignore_ascii_case(SURFACE_ACTIVATION_ARG) {
            index += 1;
            if index >= args.len() {
                return false;
            }
            index += 1;
            continue;
        }
        if tool_activation.is_some() && strip_surface_activation_eq(arg).is_some() {
            index += 1;
            continue;
        }
        return false;
    }
    true
}

/// Encodes a [`ShellActivationRequest`] into the 4-byte LE length-prefixed wire frame.
pub fn encode_activation_frame(request: &ShellActivationRequest) -> Result<Vec<u8>, PlatformError> {
    let normalized = normalize_shell_request(request.clone())?;
    let payload = serde_json::to_vec(&normalized)
        .map_err(|err| PlatformError::Protocol(format!("Failed to serialize activation frame: {err}")))?;
    if payload.is_empty() || payload.len() > MAX_ACTIVATION_FRAME_LEN {
        return Err(PlatformError::Protocol(format!(
            "Activation frame length {} is outside 1..={MAX_ACTIVATION_FRAME_LEN}.",
            payload.len()
        )));
    }
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as i32).to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Validates and decodes the 4-byte little-endian length prefix of an activation frame.
pub fn decode_activation_length(header: [u8; 4]) -> Result<usize, PlatformError> {
    let length = i32::from_le_bytes(header);
    if length <= 0 || (length as usize) > MAX_ACTIVATION_FRAME_LEN {
        return Err(PlatformError::Protocol(format!(
            "Activation frame length {length} is outside 1..={MAX_ACTIVATION_FRAME_LEN}."
        )));
    }
    Ok(length as usize)
}

/// Deserializes and validates a raw UTF-8 JSON activation payload.
pub fn decode_activation_payload(payload: &[u8]) -> Result<ShellActivationRequest, PlatformError> {
    if payload.is_empty() || payload.len() > MAX_ACTIVATION_FRAME_LEN {
        return Err(PlatformError::Protocol(format!(
            "Activation payload length {} is outside 1..={MAX_ACTIVATION_FRAME_LEN}.",
            payload.len()
        )));
    }
    let parsed: ShellActivationRequest = serde_json::from_slice(payload)
        .map_err(|err| PlatformError::Protocol(format!("Invalid activation JSON: {err}")))?;
    normalize_shell_request(parsed)
}

/// Writes one length-prefixed activation frame to any `std::io::Write`.
pub fn write_activation_frame<W: Write>(
    writer: &mut W,
    request: &ShellActivationRequest,
) -> Result<(), PlatformError> {
    let frame = encode_activation_frame(request)?;
    writer
        .write_all(&frame)
        .and_then(|()| writer.flush())
        .map_err(|err| PlatformError::Protocol(format!("Failed to write activation frame: {err}")))
}

/// Reads and validates one length-prefixed activation frame from any `std::io::Read`.
pub fn read_activation_frame<R: Read>(reader: &mut R) -> Result<ShellActivationRequest, PlatformError> {
    let mut header = [0u8; 4];
    reader
        .read_exact(&mut header)
        .map_err(|err| PlatformError::Protocol(format!("Failed to read frame header: {err}")))?;
    let len = decode_activation_length(header)?;
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .map_err(|err| PlatformError::Protocol(format!("Failed to read frame payload: {err}")))?;
    decode_activation_payload(&payload)
}

fn normalize_shell_request(
    mut request: ShellActivationRequest,
) -> Result<ShellActivationRequest, PlatformError> {
    if let Some(tool) = request.tool_activation {
        request.tool_activation = Some(normalize_tool_activation(tool).ok_or_else(|| {
            PlatformError::Protocol("Nested ToolActivation request is invalid.".to_owned())
        })?);
    }
    Ok(request)
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(hex_upper(byte >> 4));
            out.push(hex_upper(byte & 0x0F));
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => unreachable!(),
    }
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = from_hex(bytes[i + 1])?;
            let lo = from_hex(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn from_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Single-instance ownership guard compatible with `Local\MyPowerTools.Shell`.
#[cfg(windows)]
pub struct ShellInstanceLock {
    handle: crate::ipc::OwnedHandle,
    acquired: bool,
}

#[cfg(windows)]
impl ShellInstanceLock {
    /// Attempts to acquire the named mutex without waiting.
    pub fn acquire(mutex_name: Option<&str>) -> Result<Self, PlatformError> {
        use std::ptr;
        use windows_sys::Win32::Foundation::{
            GetLastError, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        use crate::wide::{has_interior_nul, to_wide_null};

        let name = mutex_name.unwrap_or(SHELL_MUTEX_NAME);
        if name.trim().is_empty() || has_interior_nul(name) {
            return Err(PlatformError::Validation(
                "Shell instance mutex name must be non-empty and free of NUL characters."
                    .to_owned(),
            ));
        }
        let wide = to_wide_null(name);
        let handle = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(PlatformError::os("CreateMutexW", unsafe { GetLastError() }));
        }
        let owned = crate::ipc::OwnedHandle(handle);
        let wait = unsafe { WaitForSingleObject(owned.as_raw(), 0) };
        let acquired = if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            true
        } else if wait == WAIT_TIMEOUT {
            false
        } else {
            return Err(PlatformError::os("WaitForSingleObject(mutex)", unsafe {
                GetLastError()
            }));
        };
        Ok(Self {
            handle: owned,
            acquired,
        })
    }

    /// Returns `true` when this instance acquired exclusive ownership.
    pub fn is_acquired(&self) -> bool {
        self.acquired
    }
}

#[cfg(windows)]
impl Drop for ShellInstanceLock {
    fn drop(&mut self) {
        if self.acquired {
            unsafe {
                // Best-effort release in case Drop runs on a thread other than the acquirer.
                windows_sys::Win32::System::Threading::ReleaseMutex(self.handle.as_raw());
            }
        }
    }
}

/// Non-Windows cfg-portability lock using a process-local set (real POSIX locking lives in
/// `mpt-macos` / `mpt-linux`).
#[cfg(not(windows))]
pub struct ShellInstanceLock {
    name: String,
    acquired: bool,
}

#[cfg(not(windows))]
static PROCESS_LOCKS: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

#[cfg(not(windows))]
impl ShellInstanceLock {
    pub fn acquire(mutex_name: Option<&str>) -> Result<Self, PlatformError> {
        let name = mutex_name.unwrap_or(SHELL_MUTEX_NAME).to_owned();
        if name.trim().is_empty() || crate::wide::has_interior_nul(&name) {
            return Err(PlatformError::Validation(
                "Shell instance mutex name must be non-empty and free of NUL characters."
                    .to_owned(),
            ));
        }
        let acquired = PROCESS_LOCKS
            .lock()
            .map_err(|_| PlatformError::Closed("Process lock registry poisoned."))?
            .insert(name.clone());
        Ok(Self { name, acquired })
    }

    pub fn is_acquired(&self) -> bool {
        self.acquired
    }
}

#[cfg(not(windows))]
impl Drop for ShellInstanceLock {
    fn drop(&mut self) {
        if self.acquired {
            if let Ok(mut guard) = PROCESS_LOCKS.lock() {
                guard.remove(&self.name);
            }
        }
    }
}

/// Background server listening on `\\.\pipe\MyPowerTools.ShellActivation` (or a custom name).
///
/// Sends `0x06` (`ACTIVATION_ACKNOWLEDGED`) immediately upon validating the frame, before
/// delivering the request to the ordered callback worker. Dropping [`ShellActivationServer`]
/// signals shutdown non-blockingly without joining threads.
#[cfg(windows)]
pub struct ShellActivationServer {
    shared: Arc<ActivationServerShared>,
    listener_thread: Option<JoinHandle<()>>,
    dispatch_thread: Option<JoinHandle<()>>,
}

#[cfg(windows)]
struct ActivationServerShared {
    shutting_down: AtomicBool,
    shutdown_event: crate::ipc::OwnedHandle,
    dispatch_tx: Mutex<Option<mpsc::Sender<ShellActivationRequest>>>,
}

#[cfg(windows)]
impl ShellActivationServer {
    /// Starts the cross-elevation activation listener on `pipe_name` (defaults to
    /// [`SHELL_ACTIVATION_PIPE_NAME`]).
    pub fn start(
        pipe_name: Option<&str>,
        on_request: impl Fn(ShellActivationRequest) + Send + Sync + 'static,
    ) -> Result<Self, PlatformError> {
        use std::thread;

        let effective_name = pipe_name.unwrap_or(SHELL_ACTIVATION_PIPE_NAME).to_owned();
        crate::ipc::format_pipe_path(&effective_name)?;
        let shutdown_event = crate::ipc::create_manual_reset_event()?;
        let (dispatch_tx, dispatch_rx) = mpsc::channel::<ShellActivationRequest>();

        let shared = Arc::new(ActivationServerShared {
            shutting_down: AtomicBool::new(false),
            shutdown_event,
            dispatch_tx: Mutex::new(Some(dispatch_tx)),
        });

        let dispatch_shared = Arc::clone(&shared);
        let dispatch_thread = thread::Builder::new()
            .name("mpt-shell-activation-dispatch".to_owned())
            .spawn(move || {
                while let Ok(request) = dispatch_rx.recv() {
                    if dispatch_shared.shutting_down.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        on_request(request);
                    }));
                }
            })
            .map_err(|err| PlatformError::Protocol(format!("Failed to spawn dispatch thread: {err}")))?;

        let listener_shared = Arc::clone(&shared);
        let listener_thread = match thread::Builder::new()
            .name("mpt-shell-activation".to_owned())
            .spawn(move || run_activation_server(&effective_name, listener_shared))
        {
            Ok(handle) => handle,
            Err(err) => {
                // Break the dispatch_tx Arc cycle so dispatch_thread exits cleanly.
                shared.shutting_down.store(true, Ordering::Release);
                if let Ok(mut tx) = shared.dispatch_tx.lock() {
                    *tx = None;
                }
                crate::ipc::signal_event(&shared.shutdown_event);
                return Err(PlatformError::Protocol(format!(
                    "Failed to spawn listener thread: {err}"
                )));
            }
        };

        Ok(Self {
            shared,
            listener_thread: Some(listener_thread),
            dispatch_thread: Some(dispatch_thread),
        })
    }

    /// Signals non-blocking shutdown without joining threads.
    pub fn request_shutdown(&self) {
        if self.shared.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Ok(mut tx) = self.shared.dispatch_tx.lock() {
            *tx = None;
        }
        crate::ipc::signal_event(&self.shared.shutdown_event);
    }

    /// Shuts down and waits up to `timeout` for listener and dispatch threads to finish.
    pub fn shutdown_and_wait(mut self, timeout: Duration) -> bool {
        self.request_shutdown();
        let deadline = Instant::now() + timeout;
        let mut exited = true;
        if let Some(handle) = self.listener_thread.take() {
            exited &= join_with_deadline(handle, deadline);
        }
        if let Some(handle) = self.dispatch_thread.take() {
            exited &= join_with_deadline(handle, deadline);
        }
        exited
    }
}

#[cfg(windows)]
impl Drop for ShellActivationServer {
    fn drop(&mut self) {
        self.request_shutdown();
    }
}

#[cfg(windows)]
fn join_with_deadline(handle: JoinHandle<()>, deadline: Instant) -> bool {
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = handle.join();
    true
}

#[cfg(windows)]
fn run_activation_server(pipe_name: &str, shared: Arc<ActivationServerShared>) {
    use crate::ipc::{AcceptOutcome, create_cross_elevation_pipe_server};

    let mut server = None;
    while !shared.shutting_down.load(Ordering::Acquire) {
        if server.is_none() {
            match create_cross_elevation_pipe_server(pipe_name, 1, true) {
                Ok(stream) => server = Some(stream),
                Err(_) => {
                    wait_shutdown_or_delay(&shared.shutdown_event, LISTENER_RETRY_DELAY);
                    continue;
                }
            }
        }

        let stream = server.as_ref().expect("pipe server initialized");
        match stream.accept_connection(&shared.shutdown_event) {
            Ok(AcceptOutcome::Connected) => {
                if let Some(request) = serve_one_connection(stream, &shared) {
                    if !shared.shutting_down.load(Ordering::Acquire) {
                        if let Ok(guard) = shared.dispatch_tx.lock() {
                            if let Some(tx) = guard.as_ref() {
                                let _ = tx.send(request);
                            }
                        }
                    }
                }
                stream.disconnect();
            }
            Ok(AcceptOutcome::Shutdown) => break,
            Err(_) => {
                stream.disconnect();
                server = None;
                wait_shutdown_or_delay(&shared.shutdown_event, LISTENER_RETRY_DELAY);
            }
        }
    }
}

#[cfg(windows)]
fn serve_one_connection(
    stream: &crate::ipc::OwnedPipeStream,
    shared: &ActivationServerShared,
) -> Option<ShellActivationRequest> {
    let deadline = Instant::now() + REQUEST_RECEIVE_TIMEOUT;
    let mut header = [0u8; 4];
    stream
        .read_exact_timeout(&mut header, deadline, Some(&shared.shutdown_event))
        .ok()?;
    let len = decode_activation_length(header).ok()?;
    let mut payload = vec![0u8; len];
    stream
        .read_exact_timeout(&mut payload, deadline, Some(&shared.shutdown_event))
        .ok()?;
    let request = decode_activation_payload(&payload).ok()?;

    if shared.shutting_down.load(Ordering::Acquire) {
        return None;
    }

    // Acknowledge receipt immediately before invoking presentation callback.
    stream
        .write_all_timeout(
            &[ACTIVATION_ACKNOWLEDGED],
            deadline,
            Some(&shared.shutdown_event),
        )
        .ok()?;

    // Wait briefly for the client to read the ACK and close, without risking an
    // unbounded FlushFileBuffers block if a client hangs or shutdown is requested.
    let drain_deadline = deadline.min(Instant::now() + ACK_DRAIN_TIMEOUT);
    let mut drain = [0u8; 1];
    let _ = stream.read_exact_timeout(&mut drain, drain_deadline, Some(&shared.shutdown_event));
    Some(request)
}

#[cfg(windows)]
fn wait_shutdown_or_delay(shutdown_event: &crate::ipc::OwnedHandle, delay: Duration) {
    unsafe {
        windows_sys::Win32::System::Threading::WaitForSingleObject(
            shutdown_event.as_raw(),
            delay.as_millis().min(u32::MAX as u128 - 1) as u32,
        );
    }
}

/// Forwards a [`ShellActivationRequest`] to a running instance and waits for the `0x06` ACK.
#[cfg(windows)]
pub fn try_forward_activation(
    request: &ShellActivationRequest,
    timeout: Duration,
    pipe_name: Option<&str>,
) -> bool {
    let Ok(frame) = encode_activation_frame(request) else {
        return false;
    };
    let effective_name = pipe_name.unwrap_or(SHELL_ACTIVATION_PIPE_NAME);
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        let connect_budget = remaining.min(Duration::from_millis(250));
        match crate::ipc::connect_pipe_client(effective_name, connect_budget) {
            Ok(pipe) => {
                let _ = crate::foreground::allow_set_foreground_for_pipe_server(pipe.as_raw_handle());
                if pipe.write_all_timeout(&frame, deadline, None).is_ok() {
                    let mut ack = [0u8; 1];
                    return pipe.read_exact_timeout(&mut ack, deadline, None).is_ok()
                        && ack[0] == ACTIVATION_ACKNOWLEDGED;
                }
                if let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                    std::thread::sleep(rem.min(Duration::from_millis(100)));
                }
            }
            Err(_) => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                std::thread::sleep(rem.min(Duration::from_millis(100)));
            }
        }
    }
    false
}

/// Fast launcher handshake matching `MyPowerTools.App/Program.cs` (40ms connect, 250ms ACK).
#[cfg(windows)]
pub fn try_fast_activate_running_shell(tool_activation: Option<&ToolActivationRequest>) -> bool {
    let request = match tool_activation {
        Some(tool) => ShellActivationRequest::for_tool(tool.clone()),
        None => ShellActivationRequest::focus_shell(),
    };
    let Ok(frame) = encode_activation_frame(&request) else {
        return false;
    };
    let Ok(pipe) = crate::ipc::connect_pipe_client(SHELL_ACTIVATION_PIPE_NAME, FAST_CONNECT_TIMEOUT)
    else {
        return false;
    };
    let _ = crate::foreground::allow_set_foreground_for_pipe_server(pipe.as_raw_handle());
    let deadline = Instant::now() + FAST_ACK_TIMEOUT;
    if pipe.write_all_timeout(&frame, deadline, None).is_err() {
        return false;
    }
    let mut ack = [0u8; 1];
    pipe.read_exact_timeout(&mut ack, deadline, None).is_ok() && ack[0] == ACTIVATION_ACKNOWLEDGED
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub struct ShellActivationServer;

#[cfg(not(windows))]
impl ShellActivationServer {
    pub fn start(
        _pipe_name: Option<&str>,
        _on_request: impl Fn(ShellActivationRequest) + Send + Sync + 'static,
    ) -> Result<Self, PlatformError> {
        Err(PlatformError::Unsupported(
            "Windows ShellActivation named pipe requires Windows.",
        ))
    }

    pub fn request_shutdown(&self) {}

    pub fn shutdown_and_wait(self, _timeout: Duration) -> bool {
        true
    }
}

#[cfg(not(windows))]
pub fn try_forward_activation(
    _request: &ShellActivationRequest,
    _timeout: Duration,
    _pipe_name: Option<&str>,
) -> bool {
    false
}

#[cfg(not(windows))]
pub fn try_fast_activate_running_shell(_tool_activation: Option<&ToolActivationRequest>) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn tool_activation_protocol_round_trips_and_honors_suppression() {
        let expected = ToolActivationRequest {
            tool_id: "remote-notifications".to_owned(),
            route_id: "inbox".to_owned(),
            activation_uri: "mypowertools://remote-notification?id=message%2Fid%2042".to_owned(),
            suppress_shell_window: true,
        };

        let serialized = serialize_tool_activation(&expected).expect("serializes");
        let parsed = parse_tool_activation_args(&[
            SURFACE_ACTIVATION_ARG.to_owned(),
            serialized.clone(),
        ])
        .expect("parses space form");
        assert_eq!(parsed, expected);

        let parsed_eq =
            parse_tool_activation_args(&[format!("{SURFACE_ACTIVATION_ARG}={serialized}")])
                .expect("parses equals form");
        assert_eq!(parsed_eq, expected);

        let shell_req = ShellActivationRequest::for_tool(parsed);
        assert!(!shell_req.show_shell);
        assert!(!shell_req.shutdown_shell);
    }

    #[test]
    fn product_activation_uri_round_trips_and_rejects_bad_routes() {
        let expected = ToolActivationRequest {
            tool_id: "remote-notifications".to_owned(),
            route_id: "inbox".to_owned(),
            activation_uri: "mypowertools://remote-notification?id=message%2F42".to_owned(),
            suppress_shell_window: true,
        };
        let uri = create_product_activation_uri(&expected).expect("uri builds");
        assert!(uri.starts_with("mypowertools://activate?payload="));
        assert_eq!(parse_product_activation_uri(&uri), Some(expected));

        assert_eq!(
            parse_product_activation_uri("mypowertools://activate?payload=%ZZ"),
            None
        );
        assert_eq!(
            parse_product_activation_uri("mypowertools://other?payload=%7B%7D"),
            None
        );
        assert_eq!(
            parse_product_activation_uri("https://activate?payload=%7B%7D"),
            None
        );
    }

    #[test]
    fn tool_activation_rejects_invalid_targets() {
        for bad in [
            "",
            "{}",
            r#"{"ToolId":"bad id","RouteId":"inbox","ActivationUri":"mypowertools://remote-notification?id=1"}"#,
            r#"{"ToolId":"remote-notifications","RouteId":"inbox","ActivationUri":"relative"}"#,
        ] {
            assert_eq!(deserialize_tool_activation(bad), None, "payload={bad}");
        }
    }

    #[test]
    fn framing_matches_csharp_wire_format_and_rejects_invalid_lengths() {
        // Exact literal emitted by MyPowerTools.App/Program.cs FocusShellPayload.
        let legacy_focus = br#"{"ToolActivation":null,"ShowShell":true}"#;
        let decoded = decode_activation_payload(legacy_focus).expect("legacy focus payload decodes");
        assert_eq!(decoded, ShellActivationRequest::focus_shell());

        let tool_req = ShellActivationRequest::for_tool(ToolActivationRequest {
            tool_id: "paste-image".to_owned(),
            route_id: String::new(),
            activation_uri: "mypowertools://paste-image/open".to_owned(),
            suppress_shell_window: false,
        });
        let mut buf = Vec::new();
        write_activation_frame(&mut buf, &tool_req).expect("writes frame");
        let len = i32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        assert_eq!(len, buf.len() - 4);
        let round_tripped = read_activation_frame(&mut Cursor::new(&buf)).expect("reads frame");
        assert_eq!(round_tripped, tool_req);

        assert!(decode_activation_length(0i32.to_le_bytes()).is_err());
        assert!(decode_activation_length((-1i32).to_le_bytes()).is_err());
        assert!(decode_activation_length(((MAX_ACTIVATION_FRAME_LEN + 1) as i32).to_le_bytes()).is_err());
        assert!(decode_activation_payload(b"hello").is_err());
        assert!(decode_activation_payload(b"null").is_err());
    }

    #[test]
    fn fast_activation_and_arg_normalization_match_launcher_rules() {
        let tool = ToolActivationRequest {
            tool_id: "remote-notifications".to_owned(),
            route_id: "inbox".to_owned(),
            activation_uri: "mypowertools://remote-notification?id=42".to_owned(),
            suppress_shell_window: false,
        };
        let uri = create_product_activation_uri(&tool).unwrap();
        let normalized = normalize_activation_args(&[uri]);
        assert_eq!(normalized[0], SURFACE_ACTIVATION_ARG);
        assert!(can_use_fast_activation(&normalized, Some(&tool)));

        let with_extra = vec!["--unknown".to_owned()];
        assert!(!can_use_fast_activation(&with_extra, None));
        let with_data_root = vec!["--data-root".to_owned(), r"C:\tmp".to_owned()];
        assert!(can_use_fast_activation(&with_data_root, None));
        let dangling_data_root = vec!["--data-root".to_owned()];
        assert!(!can_use_fast_activation(&dangling_data_root, None));
    }

    #[test]
    fn surface_activation_args_handle_non_ascii_utf8_without_panicking() {
        let straddling = format!("{}😀tail", "a".repeat(SURFACE_ACTIVATION_ARG.len() - 1));
        assert_eq!(parse_tool_activation_args(&[straddling.clone()]), None);
        let tool = ToolActivationRequest {
            tool_id: "paste-image".to_owned(),
            route_id: String::new(),
            activation_uri: "mypowertools://paste-image/open".to_owned(),
            suppress_shell_window: false,
        };
        assert!(!can_use_fast_activation(&[straddling], Some(&tool)));
    }

    #[test]
    fn resident_lifecycle_requests_distinguish_prewarm_and_shutdown() {
        assert!(!ShellActivationRequest::prewarm_shell().show_shell);
        assert!(!ShellActivationRequest::prewarm_shell().shutdown_shell);
        assert!(!ShellActivationRequest::shutdown().show_shell);
        assert!(ShellActivationRequest::shutdown().shutdown_shell);
    }

    #[test]
    fn shell_instance_lock_allows_one_owner() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "Local\\MyPowerTools.Shell.Tests.{}.{id}",
            std::process::id()
        );
        let first = ShellInstanceLock::acquire(Some(&name)).expect("first acquire");
        assert!(first.is_acquired());

        let contender_name = name.clone();
        let second_acquired = std::thread::spawn(move || {
            let second = ShellInstanceLock::acquire(Some(&contender_name)).expect("second acquire");
            second.is_acquired()
        })
        .join()
        .expect("thread joined");
        assert!(!second_acquired);
        drop(first);
    }

    #[cfg(windows)]
    #[test]
    fn shell_activation_pipe_round_trips_acknowledges_early_and_recovers_from_invalid_frames() {
        use std::sync::atomic::AtomicU64;

        static PIPE_COUNTER: AtomicU64 = AtomicU64::new(0);
        let pipe_name = format!(
            "MptShellActivation.RustTest.{}.{}",
            std::process::id(),
            PIPE_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_cb = Arc::clone(&received);

        let server = ShellActivationServer::start(Some(&pipe_name), move |req| {
            let _ = started_tx.send(());
            if req.show_shell && req.tool_activation.is_none() {
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
            }
            received_cb.lock().unwrap().push(req);
            let _ = done_tx.send(());
        })
        .expect("server starts");

        // 1. Wait until the listener creates the pipe, then verify an invalid frame gets no ACK.
        let connect_deadline = Instant::now() + Duration::from_secs(2);
        let pipe = loop {
            match crate::ipc::connect_pipe_client(&pipe_name, Duration::from_millis(200)) {
                Ok(stream) => break stream,
                Err(_) if Instant::now() < connect_deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("activation pipe did not become reachable: {err}"),
            }
        };
        let dl = Instant::now() + Duration::from_secs(2);
        let mut bad = Vec::new();
        bad.extend_from_slice(&5i32.to_le_bytes());
        bad.extend_from_slice(b"hello");
        pipe.write_all_timeout(&bad, dl, None)
            .expect("writes invalid frame");
        let mut ack = [0u8; 1];
        let got_ack = pipe.read_exact_timeout(&mut ack, dl, None).is_ok()
            && ack[0] == ACTIVATION_ACKNOWLEDGED;
        assert!(!got_ack);
        drop(pipe);

        // 2. FocusShell ACK returns before blocked presentation completes.
        assert!(try_forward_activation(
            &ShellActivationRequest::focus_shell(),
            Duration::from_secs(3),
            Some(&pipe_name),
        ));
        assert!(started_rx.recv_timeout(Duration::from_secs(3)).is_ok());
        assert!(done_rx.try_recv().is_err());
        let _ = release_tx.send(());
        assert!(done_rx.recv_timeout(Duration::from_secs(3)).is_ok());

        // 3. Tool activation round-trips cleanly.
        let tool_req = ShellActivationRequest::for_tool(ToolActivationRequest {
            tool_id: "remote-notifications".to_owned(),
            route_id: "inbox".to_owned(),
            activation_uri: "mypowertools://remote-notification?id=42".to_owned(),
            suppress_shell_window: true,
        });
        assert!(try_forward_activation(
            &tool_req,
            Duration::from_secs(3),
            Some(&pipe_name),
        ));
        assert!(done_rx.recv_timeout(Duration::from_secs(3)).is_ok());

        let delivered = received.lock().unwrap().clone();
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0], ShellActivationRequest::focus_shell());
        assert_eq!(delivered[1], tool_req);
        assert!(server.shutdown_and_wait(Duration::from_secs(3)));
    }

    #[cfg(windows)]
    #[test]
    fn shell_activation_server_shuts_down_promptly_with_unread_ack_client() {
        use std::sync::atomic::AtomicU64;

        static HUNG_COUNTER: AtomicU64 = AtomicU64::new(0);
        let pipe_name = format!(
            "MptShellActivation.HungTest.{}.{}",
            std::process::id(),
            HUNG_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let (received_tx, received_rx) = mpsc::channel();
        let server = ShellActivationServer::start(Some(&pipe_name), move |req| {
            let _ = received_tx.send(req);
        })
        .expect("server starts");

        let connect_deadline = Instant::now() + Duration::from_secs(2);
        let pipe = loop {
            match crate::ipc::connect_pipe_client(&pipe_name, Duration::from_millis(200)) {
                Ok(stream) => break stream,
                Err(_) if Instant::now() < connect_deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("activation pipe did not become reachable: {err}"),
            }
        };
        let frame = encode_activation_frame(&ShellActivationRequest::focus_shell())
            .expect("frame encodes");
        pipe.write_all_timeout(&frame, Instant::now() + Duration::from_secs(2), None)
            .expect("writes request");

        // Deliberately keep `pipe` open without reading the 0x06 ACK.
        let started = Instant::now();
        assert!(server.shutdown_and_wait(Duration::from_secs(2)));
        assert!(started.elapsed() < Duration::from_millis(2500));
        let _ = received_rx.try_recv();
        drop(pipe);
    }
}
