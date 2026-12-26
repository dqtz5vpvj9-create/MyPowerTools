//! Bearer-token persistence, constant-time comparison, and tonic auth interceptors.
//!
//! Preserves exact header names, env vars, relative token paths, and error messages
//! from `src/MyPowerTools.Ipc.Shared/AuthTokenStore.cs`,
//! `src/MyPowerTools.HostControl.Contracts/HostControlAuthOptions.cs`, and
//! `src/MyPowerTools.ServiceManager.Client/ServiceManagerAdminClient.cs`.

use anyhow::{Context, Result, anyhow};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tonic::metadata::{Ascii, MetadataKey, MetadataMap, MetadataValue};
use tonic::service::Interceptor;
use tonic::{Request, Status};

/// Metadata header carrying the Runner HostControl bearer token.
pub const HOST_CONTROL_AUTH_HEADER: &str = "x-mpt-hostcontrol-token";

/// Metadata header carrying the ServiceManager bearer token.
pub const SERVICE_MANAGER_AUTH_HEADER: &str = "x-mpt-servicemanager-token";

/// Metadata header carrying a scoped caller's tool id for ServiceManager authorization.
pub const CALLER_TOOL_HEADER: &str = "x-mpt-caller-tool";

/// Env var overriding the data root directory for token discovery.
pub const DATA_ROOT_ENV: &str = "MPT_DATA_ROOT";

/// Env var overriding the ServiceManager IPC endpoint address.
pub const SERVICE_MANAGER_ENDPOINT_ENV: &str = "MPT_SERVICEMANAGER_ENDPOINT";

/// Relative token path for Runner HostControl under the data root.
pub const HOST_CONTROL_TOKEN_REL_PATH: &str = "state/hostcontrol.token";

/// Relative token path for ServiceManager under the data root.
pub const SERVICE_MANAGER_TOKEN_REL_PATH: &str = "state/servicemanager.token";

/// Minimum accepted bearer token length (matches `AuthTokenStore.TryReadToken`).
pub const MIN_TOKEN_LEN: usize = 32;

/// Number of CSPRNG bytes encoded for newly generated tokens (base64url without padding => 43 chars).
pub const GENERATED_TOKEN_BYTES: usize = 32;

const UNAUTHENTICATED_MESSAGE: &str = "IPC authentication failed.";
const TOKEN_READ_ATTEMPTS: usize = 5;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Persistent bearer-token store shared between a host process (creates/persists token)
/// and its clients (read token).
#[derive(Debug, Clone)]
pub struct AuthTokenStore {
    env_var: String,
    token_rel_path: PathBuf,
}

impl AuthTokenStore {
    /// Creates a token store rooted at `env_var` (or platform LocalApplicationData fallback).
    pub fn new(env_var: impl Into<String>, token_rel_path: impl Into<PathBuf>) -> Result<Self> {
        let env_var = env_var.into();
        let token_rel_path = token_rel_path.into();
        if env_var.trim().is_empty() {
            return Err(anyhow!("environment variable name is required"));
        }
        if token_rel_path.as_os_str().is_empty() {
            return Err(anyhow!("token relative path is required"));
        }
        Ok(Self {
            env_var,
            token_rel_path,
        })
    }

    /// Store for the Runner HostControl token (`MPT_DATA_ROOT` / `state/hostcontrol.token`).
    pub fn host_control() -> Self {
        Self {
            env_var: DATA_ROOT_ENV.to_owned(),
            token_rel_path: PathBuf::from(HOST_CONTROL_TOKEN_REL_PATH),
        }
    }

    /// Store for the ServiceManager token (`MPT_DATA_ROOT` / `state/servicemanager.token`).
    pub fn service_manager() -> Self {
        Self {
            env_var: DATA_ROOT_ENV.to_owned(),
            token_rel_path: PathBuf::from(SERVICE_MANAGER_TOKEN_REL_PATH),
        }
    }

    /// Environment variable name checked for data-root overrides.
    pub fn env_var(&self) -> &str {
        &self.env_var
    }

    /// Token file path relative to the data root.
    pub fn token_rel_path(&self) -> &Path {
        &self.token_rel_path
    }

    /// Resolves the default data root from `self.env_var` or platform LocalApplicationData.
    pub fn default_data_root(&self) -> Option<PathBuf> {
        if let Some(override_root) = std::env::var_os(&self.env_var)
            && !override_root.is_empty()
        {
            return Some(PathBuf::from(override_root));
        }

        platform_local_data_dir().map(|base| base.join("MyPowerTools"))
    }

    /// Resolves the full token file path for an explicit or default data root.
    pub fn token_path(&self, data_root: Option<&Path>) -> Result<PathBuf> {
        let root = match data_root {
            Some(path) => path.to_path_buf(),
            None => self
                .default_data_root()
                .ok_or_else(|| anyhow!("could not determine default data root"))?,
        };
        Ok(root.join(&self.token_rel_path))
    }

    /// Reads an existing valid token (length >= 32 after trimming), retrying briefly on
    /// transient I/O errors. Returns `None` if missing, unreadable, or too short.
    pub fn try_read_token(&self, data_root: Option<&Path>) -> Option<String> {
        let path = self.token_path(data_root).ok()?;
        try_read_token_at(&path)
    }

    /// Returns the existing valid token if present, or atomically generates and persists a new one.
    pub fn get_or_create_token(&self, data_root: Option<&Path>) -> Result<String> {
        let path = self.token_path(data_root)?;
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("token path '{}' has no parent directory", path.display()))?;
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create token directory '{}'", parent.display())
            })?;
        }

        if let Some(existing) = try_read_token_at(&path) {
            return Ok(existing);
        }

        let token = generate_token()?;
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = random_u64()?;
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("token");
        let temp_path = parent.join(format!(
            ".{file_name}.{}.{seq}.{nonce:016x}.tmp",
            std::process::id()
        ));

        let write_result = write_token_temp_file(&temp_path, &token);
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&temp_path);
            return Err(err);
        }

        if let Err(err) = std::fs::rename(&temp_path, &path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(err).with_context(|| {
                format!(
                    "failed to move temp token file '{}' to '{}'",
                    temp_path.display(),
                    path.display()
                )
            });
        }

        apply_token_file_hardening(&path);
        Ok(token)
    }
}

fn try_read_token_at(path: &Path) -> Option<String> {
    for attempt in 0..TOKEN_READ_ATTEMPTS {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let token = raw.trim();
                return (token.len() >= MIN_TOKEN_LEN).then(|| token.to_owned());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) if attempt + 1 < TOKEN_READ_ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(15 * (attempt as u64 + 1)));
            }
            Err(_) => return None,
        }
    }
    None
}

fn write_token_temp_file(temp_path: &Path, token: &str) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts
        .open(temp_path)
        .with_context(|| format!("failed to create temp token file '{}'", temp_path.display()))?;
    file.write_all(token.as_bytes())
        .with_context(|| format!("failed to write temp token file '{}'", temp_path.display()))?;
    file.flush()
        .with_context(|| format!("failed to flush temp token file '{}'", temp_path.display()))?;
    Ok(())
}

fn apply_token_file_hardening(path: &Path) {
    #[cfg(windows)]
    {
        windows_mark_hidden(path);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(windows)]
fn windows_mark_hidden(path: &Path) {
    use std::os::windows::ffi::OsStrExt;

    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileAttributesW(file_name: *const u16) -> u32;
        fn SetFileAttributesW(file_name: *const u16, file_attributes: u32) -> i32;
    }

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 string alive for both calls.
    unsafe {
        let attrs = GetFileAttributesW(wide.as_ptr());
        if attrs != INVALID_FILE_ATTRIBUTES {
            let _ = SetFileAttributesW(wide.as_ptr(), attrs | FILE_ATTRIBUTE_HIDDEN);
        }
    }
}

fn platform_local_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }

    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
            })
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| PathBuf::from(home).join(".local").join("share"))
            })
    }
}

/// Generates a 32-byte cryptographically random bearer token encoded as unpadded base64url (43 chars).
pub fn generate_token() -> Result<String> {
    let mut bytes = [0u8; GENERATED_TOKEN_BYTES];
    fill_random_bytes(&mut bytes)?;
    Ok(base64url_encode_no_pad(&bytes))
}

fn random_u64() -> Result<u64> {
    let mut bytes = [0u8; 8];
    fill_random_bytes(&mut bytes)?;
    Ok(u64::from_ne_bytes(bytes))
}

fn fill_random_bytes(buf: &mut [u8]) -> Result<()> {
    #[cfg(windows)]
    {
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

        #[link(name = "bcrypt")]
        unsafe extern "system" {
            fn BCryptGenRandom(
                algorithm: *mut core::ffi::c_void,
                buffer: *mut u8,
                buffer_len: u32,
                flags: u32,
            ) -> i32;
        }

        let len = u32::try_from(buf.len()).context("random buffer exceeds u32::MAX")?;
        // SAFETY: `buf` is valid for writes of `len` bytes and null algorithm selects system RNG.
        let status = unsafe {
            BCryptGenRandom(
                core::ptr::null_mut(),
                buf.as_mut_ptr(),
                len,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status < 0 {
            return Err(anyhow!(
                "BCryptGenRandom failed with NTSTATUS 0x{status:08x}"
            ));
        }
        Ok(())
    }

    #[cfg(unix)]
    {
        use std::io::Read;
        let mut urandom =
            std::fs::File::open("/dev/urandom").context("failed to open /dev/urandom")?;
        urandom
            .read_exact(buf)
            .context("failed to read random bytes from /dev/urandom")?;
        Ok(())
    }
}

fn base64url_encode_no_pad(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match chunks.remainder() {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        _ => {}
    }
    out
}

/// Constant-time token comparison. Returns `false` if either token is empty or whitespace-only.
pub fn token_equals(expected: &str, supplied: Option<&str>) -> bool {
    let Some(supplied) = supplied else {
        return false;
    };
    if expected.trim().is_empty() || supplied.trim().is_empty() {
        return false;
    }

    let expected_bytes = expected.as_bytes();
    let supplied_bytes = supplied.as_bytes();
    if expected_bytes.len() != supplied_bytes.len() {
        return false;
    }

    let mut diff = 0u8;
    for (a, b) in expected_bytes.iter().zip(supplied_bytes.iter()) {
        diff |= std::hint::black_box(*a ^ *b);
    }
    std::hint::black_box(diff) == 0
}

/// Validates that `metadata` carries a matching bearer token in `header_name`.
pub fn verify_bearer_token(
    metadata: &MetadataMap,
    header_name: &str,
    expected_token: &str,
) -> Result<(), Status> {
    let key = MetadataKey::<Ascii>::from_bytes(header_name.as_bytes())
        .map_err(|_| Status::internal("invalid auth header name"))?;
    let supplied = metadata.get(&key).and_then(|value| value.to_str().ok());
    if token_equals(expected_token, supplied) {
        Ok(())
    } else {
        Err(Status::unauthenticated(UNAUTHENTICATED_MESSAGE))
    }
}

/// Reads the optional `x-mpt-caller-tool` metadata value sent by scoped ServiceManager clients.
pub fn caller_tool_id(metadata: &MetadataMap) -> Option<&str> {
    metadata
        .get(CALLER_TOOL_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
}

/// Tonic server interceptor enforcing bearer-token authentication on unary and streaming RPCs.
#[derive(Clone)]
pub struct BearerTokenServerInterceptor {
    header_name: MetadataKey<Ascii>,
    expected_token: Arc<str>,
}

impl BearerTokenServerInterceptor {
    /// Creates an interceptor validating `header_name` against `expected_token`.
    pub fn new(header_name: &str, expected_token: impl Into<Arc<str>>) -> Result<Self> {
        let key = MetadataKey::<Ascii>::from_bytes(header_name.as_bytes())
            .with_context(|| format!("invalid gRPC metadata header name '{header_name}'"))?;
        Ok(Self {
            header_name: key,
            expected_token: expected_token.into(),
        })
    }

    /// Creates an interceptor for Runner HostControl (`x-mpt-hostcontrol-token`).
    pub fn host_control(expected_token: impl Into<Arc<str>>) -> Self {
        Self {
            header_name: MetadataKey::from_static(HOST_CONTROL_AUTH_HEADER),
            expected_token: expected_token.into(),
        }
    }

    /// Creates an interceptor for ServiceManager (`x-mpt-servicemanager-token`).
    pub fn service_manager(expected_token: impl Into<Arc<str>>) -> Self {
        Self {
            header_name: MetadataKey::from_static(SERVICE_MANAGER_AUTH_HEADER),
            expected_token: expected_token.into(),
        }
    }
}

impl Interceptor for BearerTokenServerInterceptor {
    fn call(&mut self, request: Request<()>) -> Result<Request<()>, Status> {
        let supplied = request
            .metadata()
            .get(&self.header_name)
            .and_then(|value| value.to_str().ok());
        if token_equals(&self.expected_token, supplied) {
            Ok(request)
        } else {
            Err(Status::unauthenticated(UNAUTHENTICATED_MESSAGE))
        }
    }
}

type TokenProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// Tonic client interceptor injecting a bearer-token header on every RPC.
#[derive(Clone)]
pub struct BearerTokenClientInterceptor {
    header_name: MetadataKey<Ascii>,
    provider: TokenProvider,
}

impl BearerTokenClientInterceptor {
    /// Creates a client interceptor using a static token.
    pub fn new(header_name: &str, token: impl Into<String>) -> Result<Self> {
        let token = token.into();
        Self::with_provider(header_name, move || Some(token.clone()))
    }

    /// Creates a client interceptor fetching the token dynamically on each call.
    pub fn with_provider<F>(header_name: &str, provider: F) -> Result<Self>
    where
        F: Fn() -> Option<String> + Send + Sync + 'static,
    {
        let key = MetadataKey::<Ascii>::from_bytes(header_name.as_bytes())
            .with_context(|| format!("invalid gRPC metadata header name '{header_name}'"))?;
        Ok(Self {
            header_name: key,
            provider: Arc::new(provider),
        })
    }

    /// Creates a client interceptor for Runner HostControl (`x-mpt-hostcontrol-token`).
    pub fn host_control(token: impl Into<String>) -> Self {
        let token = token.into();
        Self {
            header_name: MetadataKey::from_static(HOST_CONTROL_AUTH_HEADER),
            provider: Arc::new(move || Some(token.clone())),
        }
    }

    /// Creates a client interceptor for ServiceManager (`x-mpt-servicemanager-token`).
    pub fn service_manager(token: impl Into<String>) -> Self {
        let token = token.into();
        Self {
            header_name: MetadataKey::from_static(SERVICE_MANAGER_AUTH_HEADER),
            provider: Arc::new(move || Some(token.clone())),
        }
    }
}

impl Interceptor for BearerTokenClientInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        if let Some(token) = (self.provider)()
            && !token.trim().is_empty()
        {
            let value = MetadataValue::<Ascii>::try_from(token.as_str())
                .map_err(|_| Status::invalid_argument("IPC auth token is not valid ASCII"))?;
            request
                .metadata_mut()
                .insert(self.header_name.clone(), value);
        }
        Ok(request)
    }
}

/// Tonic client interceptor injecting `x-mpt-caller-tool` for scoped ServiceManager calls.
#[derive(Clone)]
pub struct CallerToolInterceptor {
    tool_id: MetadataValue<Ascii>,
}

impl CallerToolInterceptor {
    /// Creates an interceptor attaching the given `tool_id` in `x-mpt-caller-tool`.
    pub fn new(tool_id: &str) -> Result<Self> {
        if tool_id.trim().is_empty() {
            return Err(anyhow!("caller tool id must not be empty"));
        }
        let value = MetadataValue::<Ascii>::try_from(tool_id)
            .with_context(|| format!("caller tool id '{tool_id}' is not valid ASCII metadata"))?;
        Ok(Self { tool_id: value })
    }
}

impl Interceptor for CallerToolInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        request.metadata_mut().insert(
            MetadataKey::from_static(CALLER_TOOL_HEADER),
            self.tool_id.clone(),
        );
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mpt-protocol-auth-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn token_generation_and_constant_time_equality() {
        let t1 = generate_token().unwrap();
        let t2 = generate_token().unwrap();
        assert_eq!(t1.len(), 43);
        assert_ne!(t1, t2);
        assert!(token_equals(&t1, Some(&t1)));
        assert!(!token_equals(&t1, Some(&t2)));
        assert!(!token_equals(&t1, None));
        assert!(!token_equals(&t1, Some("   ")));
        assert!(!token_equals("", Some("")));
    }

    #[test]
    fn token_store_creates_reads_and_regenerates_short_tokens() {
        let dir = unique_temp_dir("store");
        let store = AuthTokenStore::service_manager();

        assert!(store.try_read_token(Some(&dir)).is_none());
        let created = store.get_or_create_token(Some(&dir)).unwrap();
        assert!(created.len() >= MIN_TOKEN_LEN);
        assert_eq!(
            store.try_read_token(Some(&dir)).as_deref(),
            Some(created.as_str())
        );
        assert_eq!(store.get_or_create_token(Some(&dir)).unwrap(), created);

        let token_path = store.token_path(Some(&dir)).unwrap();
        std::fs::write(&token_path, "too-short").unwrap();
        assert!(store.try_read_token(Some(&dir)).is_none());

        let regenerated = store.get_or_create_token(Some(&dir)).unwrap();
        assert!(regenerated.len() >= MIN_TOKEN_LEN);
        assert_ne!(regenerated, "too-short");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interceptors_attach_and_verify_headers() {
        let token = generate_token().unwrap();
        let mut client = BearerTokenClientInterceptor::service_manager(&token);
        let mut scope = CallerToolInterceptor::new("paste-image").unwrap();
        let mut server = BearerTokenServerInterceptor::service_manager(token.as_str());

        let req = Request::new(());
        let req = client.call(req).unwrap();
        let req = scope.call(req).unwrap();
        assert_eq!(caller_tool_id(req.metadata()), Some("paste-image"));
        assert!(server.call(req).is_ok());

        let err = server.call(Request::new(())).unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert_eq!(err.message(), UNAUTHENTICATED_MESSAGE);

        let mut wrong =
            BearerTokenClientInterceptor::service_manager("wrong-token-value-123456789012345678");
        let wrong_req = wrong.call(Request::new(())).unwrap();
        assert_eq!(
            server.call(wrong_req).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
    }
}
