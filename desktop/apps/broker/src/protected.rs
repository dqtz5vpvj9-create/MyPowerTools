//! Cryptographic identity helpers, strict path/reparse validation, protected staging,
//! and hidden subprocess execution helpers.

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::time_util::bytes_to_hex_lower;

/// Legacy .NET elevated broker executable name kept for compatibility.
pub const LEGACY_BROKER_FILE_NAME: &str = "MyPowerTools.ElevatedBroker.exe";

/// Rust elevated broker executable name.
pub const RUST_BROKER_FILE_NAME: &str = "mpt-broker.exe";

/// Returns `true` when `value` has exact length `expected_len` and contains only ASCII hex digits.
pub fn is_hex(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Constant-time case-insensitive ASCII hex comparison.
pub fn fixed_hex_eq(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (a, b) in left.bytes().zip(right.bytes()) {
        diff |= a.to_ascii_lowercase() ^ b.to_ascii_lowercase();
    }
    diff == 0
}

/// Computes lowercase SHA-256 hex digest of a byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    bytes_to_hex_lower(&hasher.finalize())
}

/// Computes raw 32-byte SHA-256 digest of a byte slice.
pub fn sha256_raw(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// Computes lowercase SHA-256 hex digest of a file opened with read-only sharing.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let raw = sha256_file_raw(path)?;
    Ok(bytes_to_hex_lower(&raw))
}

/// Computes raw 32-byte SHA-256 digest of a file.
pub fn sha256_file_raw(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut file = open_shared_read(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Opens a file read-only allowing concurrent readers/writers/deletes on Windows so
/// image-locked running service hosts can still be hashed (port of `ProtectedFileStaging`).
pub fn open_shared_read(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        OpenOptions::new().read(true).share_mode(0x7).open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

/// Constant-time comparison between two 32-byte digests.
pub fn fixed_bytes_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Port of `ProtectedFileStaging.AlreadyMatches`:
/// returns `true` iff `destination` exists, is not a reparse point, is readable, and
/// hashes to `expected_sha256`.
pub fn already_matches_sha256(destination: &Path, expected_sha256: &[u8; 32]) -> bool {
    if !destination.exists() || is_reparse_point(destination) {
        return false;
    }
    match sha256_file_raw(destination) {
        Ok(actual) => fixed_bytes_eq(&actual, expected_sha256),
        Err(_) => false,
    }
}

/// Lexical path normalization without resolving symlinks. Never pops above root or prefix.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir) => out.push(component.as_os_str()),
                Some(Component::CurDir) => {}
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Rejects Windows device namespace paths (`\\?\`, `\\.\`) and NTFS alternate data streams
/// (any `:` outside a leading Windows drive prefix like `C:`).
pub fn reject_device_or_ads_path(path: &Path) -> Result<(), String> {
    let text = path.to_string_lossy();
    if text.contains('\0') {
        return Err("Path contains a NUL character.".to_owned());
    }
    let normalized = text.replace('/', "\\");
    if normalized.starts_with(r"\\?\") || normalized.starts_with(r"\\.\") {
        return Err("Device namespace paths are not allowed.".to_owned());
    }
    let bytes = normalized.as_bytes();
    let check_from = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        2
    } else {
        0
    };
    if normalized[check_from..].contains(':') {
        return Err("Alternate data streams are not allowed in broker paths.".to_owned());
    }
    Ok(())
}

/// Returns `true` if `path` is strictly inside `root` after lexical normalization.
/// Comparison is ASCII case-insensitive on Windows.
pub fn is_inside(root: &Path, path: &Path) -> bool {
    let norm_root = normalize_lexical(root);
    let norm_path = normalize_lexical(path);
    let mut r_str = norm_root.to_string_lossy().replace('/', "\\");
    let mut p_str = norm_path.to_string_lossy().replace('/', "\\");
    while r_str.ends_with('\\') && r_str.len() > 1 {
        r_str.pop();
    }
    if cfg!(windows) {
        r_str = r_str.to_ascii_lowercase();
        p_str = p_str.to_ascii_lowercase();
    }
    if !r_str.ends_with('\\') {
        r_str.push('\\');
    }
    p_str.starts_with(&r_str)
}

/// Exact normalized path equality (case-insensitive on Windows).
pub fn paths_equal(left: &Path, right: &Path) -> bool {
    let l = normalize_lexical(left).to_string_lossy().replace('/', "\\");
    let r = normalize_lexical(right)
        .to_string_lossy()
        .replace('/', "\\");
    if cfg!(windows) {
        l.eq_ignore_ascii_case(&r)
    } else {
        l == r
    }
}

/// Returns `true` if `path` exists and is a symlink (Unix) or reparse point (Windows).
pub fn is_reparse_point(path: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::win_native::is_reparse_point(path)
    }
    #[cfg(not(windows))]
    {
        match fs::symlink_metadata(path) {
            Ok(meta) => meta.file_type().is_symlink(),
            Err(_) => false,
        }
    }
}

/// Returns `true` if `path` or any existing ancestor directory is a symlink / reparse point.
pub fn contains_reparse_point(path: &Path) -> bool {
    let mut current = if path.is_file() || is_reparse_point(path) {
        if is_reparse_point(path) {
            return true;
        }
        path.parent()
    } else {
        Some(path)
    };
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() {
            break;
        }
        if is_reparse_point(dir) {
            return true;
        }
        current = dir.parent();
    }
    false
}

/// Checks for symlinks / reparse points from `path` upward stopping at `stop_at` (inclusive).
/// Useful on macOS/Linux fixtures where `/var` or `/tmp` may be system symlinks.
/// Fails closed (returns `true`) if `path` is neither equal to nor inside `stop_at`.
pub fn contains_reparse_point_within(stop_at: &Path, path: &Path) -> bool {
    let norm_stop = normalize_lexical(stop_at);
    let norm_path = normalize_lexical(path);
    if !paths_equal(&norm_stop, &norm_path) && !is_inside(&norm_stop, &norm_path) {
        return true;
    }
    let mut current: Option<&Path> = Some(&norm_path);
    while let Some(item) = current {
        if is_reparse_point(item) {
            return true;
        }
        if paths_equal(item, &norm_stop) {
            return false;
        }
        current = item.parent();
    }
    true
}

/// Returns `Err` if `path` or any ancestor contains a reparse point.
pub fn ensure_no_reparse_point(path: &Path) -> Result<(), String> {
    if contains_reparse_point(path) {
        return Err("Path contains a reparse point.".to_owned());
    }
    Ok(())
}

/// Walks upward from `path` until an existing directory is found and checks it has no reparse points.
pub fn ensure_no_reparse_point_on_existing_ancestor(path: &Path) -> Result<(), String> {
    let mut current = normalize_lexical(path);
    while !current.exists() {
        let Some(parent) = current.parent() else {
            return Err("Path has no existing ancestor directory.".to_owned());
        };
        if parent == current {
            return Err("Path has no existing ancestor directory.".to_owned());
        }
        current = parent.to_path_buf();
    }
    ensure_no_reparse_point(&current)
}

/// Verifies that `path` is an absolute existing regular file inside `Program Files` or
/// `Program Files (x86)` with no reparse points anywhere along its chain.
pub fn is_protected_location(path: &Path) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("The elevated Broker path is missing or is not absolute.".to_owned());
    }
    if !path.is_absolute() || !path.is_file() {
        return Err("The elevated Broker path is missing or is not absolute.".to_owned());
    }
    let full = normalize_lexical(path);
    let roots = protected_program_files_roots();
    if !roots.iter().any(|root| is_inside(root, &full)) {
        return Err(
            "The elevated Broker is outside an ACL-protected Program Files root.".to_owned(),
        );
    }
    if contains_reparse_point(&full) {
        return Err("The elevated Broker path contains a reparse point.".to_owned());
    }
    Ok(())
}

/// Returns `true` if `path` matches `<LOCALAPPDATA>\Programs\MyPowerTools\...\Broker\<exe>`
/// (2 or 3 relative segments, zero reparse points).
pub fn is_user_install_broker(path: &Path) -> bool {
    if !cfg!(windows) || !path.is_absolute() || !path.is_file() {
        return false;
    }
    let Some(local_app_data) = local_app_data_dir() else {
        return false;
    };
    is_user_install_broker_under(&local_app_data.join("Programs").join("MyPowerTools"), path)
}

/// Testable helper validating user-install broker layout under an explicit `install_root`.
pub fn is_user_install_broker_under(install_root: &Path, path: &Path) -> bool {
    if !path.is_absolute() || !path.is_file() {
        return false;
    }
    let full = normalize_lexical(path);
    let norm_root = normalize_lexical(install_root);
    if !is_inside(&norm_root, &full) || contains_reparse_point_within(&norm_root, &full) {
        return false;
    }
    let Ok(rel) = full.strip_prefix(&norm_root) else {
        return false;
    };
    let segments: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if segments.len() == 1 {
        let file = &segments[0];
        return file.eq_ignore_ascii_case(RUST_BROKER_FILE_NAME)
            || file.eq_ignore_ascii_case(LEGACY_BROKER_FILE_NAME);
    }
    if segments.len() != 2 && segments.len() != 3 {
        return false;
    }
    let parent = &segments[segments.len() - 2];
    let file = &segments[segments.len() - 1];
    parent.eq_ignore_ascii_case("Broker")
        && (file.eq_ignore_ascii_case(LEGACY_BROKER_FILE_NAME)
            || file.eq_ignore_ascii_case(RUST_BROKER_FILE_NAME))
}

/// Full trust check mirroring `WindowsProtectedExecutable.IsTrusted`.
pub fn is_trusted_broker(path: &Path) -> Result<(), String> {
    if is_user_install_broker(path) {
        return Ok(());
    }
    is_protected_location(path)?;

    #[cfg(windows)]
    {
        let full = normalize_lexical(path);
        crate::win_native::verify_file_not_writable(&full)?;
        let roots = protected_program_files_roots();
        let root = roots
            .into_iter()
            .find(|r| is_inside(r, &full))
            .ok_or_else(|| {
                "The elevated Broker ACL chain did not reach its protected Program Files root."
                    .to_owned()
            })?;
        let mut dir = full.parent();
        while let Some(current) = dir {
            crate::win_native::verify_dir_rejects_write_probe(current)?;
            if paths_equal(current, &root) {
                return Ok(());
            }
            dir = current.parent();
        }
        Err(
            "The elevated Broker ACL chain did not reach its protected Program Files root."
                .to_owned(),
        )
    }
    #[cfg(not(windows))]
    {
        Err("The elevated Broker path requires Windows.".to_owned())
    }
}

/// PE `IMAGE_SUBSYSTEM_WINDOWS_GUI` constant.
pub const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;

/// Parses the PE optional-header `Subsystem` field from executable bytes (supports PE32 and PE32+).
pub fn parse_pe_subsystem(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 64 || &bytes[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u32::from_le_bytes(bytes[0x3C..0x40].try_into().ok()?) as usize;
    let opt_start = pe_offset.checked_add(24)?;
    let pe_sig_end = pe_offset.checked_add(4)?;
    if pe_sig_end > bytes.len() || &bytes[pe_offset..pe_sig_end] != b"PE\0\0" {
        return None;
    }
    let magic_end = opt_start.checked_add(2)?;
    if magic_end > bytes.len() {
        return None;
    }
    let magic = u16::from_le_bytes(bytes[opt_start..magic_end].try_into().ok()?);
    // Subsystem offset within OptionalHeader is 68 for both PE32 (0x10B) and PE32+ (0x20B).
    if magic != 0x010B && magic != 0x020B {
        return None;
    }
    let subsystem_start = opt_start.checked_add(68)?;
    let subsystem_end = subsystem_start.checked_add(2)?;
    if subsystem_end > bytes.len() {
        return None;
    }
    Some(u16::from_le_bytes(
        bytes[subsystem_start..subsystem_end].try_into().ok()?,
    ))
}

/// Returns `true` when `path` is a valid PE executable compiled for the Windows GUI subsystem
/// (`IMAGE_SUBSYSTEM_WINDOWS_GUI = 2`), guaranteeing launching it will not allocate a console.
pub fn is_gui_pe_executable(path: &Path) -> Result<bool, String> {
    let mut file = open_shared_read(path).map_err(|e| format!("Failed to read executable: {e}"))?;
    let mut buf = vec![0u8; 4096];
    let mut read_total = 0usize;
    while read_total < buf.len() {
        let n = file
            .read(&mut buf[read_total..])
            .map_err(|e| format!("Failed to read executable header: {e}"))?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    buf.truncate(read_total);
    match parse_pe_subsystem(&buf) {
        Some(IMAGE_SUBSYSTEM_WINDOWS_GUI) => Ok(true),
        Some(_) => Ok(false),
        None => Err("Executable is not a valid PE32/PE32+ Windows binary.".to_owned()),
    }
}

/// Resolves the protected sibling broker binary relative to `host_executable` without
/// searching `PATH`. Checks `<host_dir>\mpt-broker.exe`, `<host_dir>\..\Broker\mpt-broker.exe`,
/// and the legacy `MyPowerTools.ElevatedBroker.exe` equivalents.
pub fn resolve_sibling_broker_executable(host_executable: &Path) -> Result<PathBuf, String> {
    reject_device_or_ads_path(host_executable)?;
    if !host_executable.is_absolute() {
        return Err("Host executable path must be absolute.".to_owned());
    }
    let norm_host = normalize_lexical(host_executable);
    let Some(host_dir) = norm_host.parent() else {
        return Err("Host executable has no parent directory.".to_owned());
    };
    let mut candidates = Vec::with_capacity(4);
    for name in [RUST_BROKER_FILE_NAME, LEGACY_BROKER_FILE_NAME] {
        candidates.push(host_dir.join(name));
    }
    if let Some(parent) = host_dir.parent() {
        let broker_dir = parent.join("Broker");
        for name in [RUST_BROKER_FILE_NAME, LEGACY_BROKER_FILE_NAME] {
            candidates.push(broker_dir.join(name));
        }
    }
    for candidate in candidates {
        if candidate.is_file() {
            reject_device_or_ads_path(&candidate)?;
            ensure_no_reparse_point(&candidate)?;
            return Ok(normalize_lexical(&candidate));
        }
    }
    Err(format!(
        "No sibling broker executable found next to {}.",
        norm_host.display()
    ))
}

/// Resolves the installed broker executable next to the current host executable or under
/// `<LOCALAPPDATA>\Programs\MyPowerTools\` / `<LOCALAPPDATA>\Programs\MyPowerTools\Broker\`.
/// Prefers `mpt-broker.exe` and falls back to `MyPowerTools.ElevatedBroker.exe`.
pub fn resolve_broker_executable() -> Result<PathBuf, String> {
    if let Ok(exe) = std::env::current_exe()
        && let Ok(sibling) = resolve_sibling_broker_executable(&exe)
    {
        return Ok(sibling);
    }
    let local = local_app_data_dir()
        .ok_or_else(|| "Windows LocalAppData directory is unavailable.".to_owned())?;
    let install_root = local.join("Programs").join("MyPowerTools");
    let broker_dir = install_root.join("Broker");
    for dir in [&install_root, &broker_dir] {
        for name in [RUST_BROKER_FILE_NAME, LEGACY_BROKER_FILE_NAME] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                reject_device_or_ads_path(&candidate)?;
                ensure_no_reparse_point(&candidate)?;
                return Ok(normalize_lexical(&candidate));
            }
        }
    }
    Err(format!(
        "MyPowerTools elevated broker is not installed under {}.",
        install_root.display()
    ))
}

/// Resolves a trusted system binary strictly inside `System32` (never searching `PATH`).
pub fn resolve_system_executable(file_name: &str) -> Result<PathBuf, String> {
    if file_name.is_empty()
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains('\0')
        || file_name == "."
        || file_name == ".."
    {
        return Err(format!("Invalid system executable name: {file_name}"));
    }
    let system_dir = system_directory()
        .ok_or_else(|| "Windows System32 directory is unavailable.".to_owned())?;
    let full = normalize_lexical(&system_dir.join(file_name));
    if !is_inside(&system_dir, &full) || !full.is_file() || is_reparse_point(&full) {
        return Err(format!(
            "Trusted Windows executable is unavailable: {}",
            full.display()
        ));
    }
    Ok(full)
}

/// Returns `%LOCALAPPDATA%` using `SHGetKnownFolderPath` on Windows.
pub fn local_app_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        crate::win_native::known_local_app_data()
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    }
}

/// Returns `%ProgramData%` using `SHGetKnownFolderPath` on Windows.
pub fn common_app_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        crate::win_native::known_program_data()
            .or_else(|| std::env::var_os("ProgramData").map(PathBuf::from))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("ProgramData").map(PathBuf::from)
    }
}

/// Returns `ProgramFiles` and `ProgramFiles(x86)` roots on Windows.
pub fn protected_program_files_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mut roots = Vec::new();
        for p in [
            crate::win_native::known_program_files(),
            crate::win_native::known_program_files_x86(),
        ]
        .into_iter()
        .flatten()
        {
            let norm = normalize_lexical(&p);
            if !roots
                .iter()
                .any(|existing: &PathBuf| paths_equal(existing, &norm))
            {
                roots.push(norm);
            }
        }
        roots
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Returns the trusted `System32` directory path on Windows.
pub fn system_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        crate::win_native::system_directory()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Returns the default MyPowerTools user data root (`<LOCALAPPDATA>\MyPowerTools`).
pub fn default_data_root() -> PathBuf {
    mpt_remap::resolve_default_data_root()
        .unwrap_or_else(|| std::env::temp_dir().join("MyPowerTools"))
}

/// Returns the current executable path normalized lexically.
pub fn current_executable_path() -> Result<PathBuf, String> {
    std::env::current_exe()
        .map(|p| normalize_lexical(&p))
        .map_err(|e| format!("Broker executable path is unavailable: {e}"))
}

/// Atomically moves `from` to `to` without overwriting an existing destination.
pub fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        crate::win_native::move_file_no_replace(from, to)
    }
    #[cfg(not(windows))]
    {
        if to.exists() || is_reparse_point(to) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "destination already exists",
            ));
        }
        fs::hard_link(from, to)?;
        let _ = fs::remove_file(from);
        Ok(())
    }
}

/// Atomically replaces `to` with `from` (used for snapshots and staged binaries).
pub fn rename_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        crate::win_native::move_file_replace(from, to)
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

/// Creates a new file exclusively (`create_new`) and writes all bytes, calling `sync_data`.
pub fn write_new_file_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_data()?;
    Ok(())
}

/// Runs a trusted executable with no console window, bounded timeout, and bounded captured output.
pub fn run_hidden_process(
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    timeout: Duration,
    max_output_bytes: usize,
) -> std::io::Result<(i32, String, String)> {
    use std::io::Read;
    let mut cmd = Command::new(executable);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW = 0x0800_0000
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = cmd.spawn()?;
    let mut stdout_handle = child.stdout.take();
    let mut stderr_handle = child.stderr.take();

    let stdout_thread = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(ref mut out) = stdout_handle {
            let mut chunk = [0u8; 8192];
            loop {
                match out.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let remaining = max_output_bytes.saturating_sub(buf.len());
                        if remaining > 0 {
                            buf.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                }
            }
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(ref mut err) = stderr_handle {
            let mut chunk = [0u8; 8192];
            loop {
                match err.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let remaining = max_output_bytes.saturating_sub(buf.len());
                        if remaining > 0 {
                            buf.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                }
            }
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "process exceeded timeout",
                ));
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    };

    let stdout_bytes = stdout_thread.join().unwrap_or_default();
    let stderr_bytes = stderr_thread.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    Ok((status.code().unwrap_or(-1), stdout, stderr))
}

/// Best-effort file deletion ignoring missing or locked files.
pub fn try_delete_file(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time_util::Timestamp;

    fn temp_dir(label: &str) -> PathBuf {
        let ts = Timestamp::now_utc();
        let dir = std::env::temp_dir().join(format!(
            "mpt-broker-prot-{label}-{}-{}-{}",
            std::process::id(),
            ts.unix_secs(),
            ts.nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hex_and_fixed_time_compare_behave_strictly() {
        assert!(is_hex("0123456789abcdefABCDEF0123456789", 32));
        assert!(!is_hex("0123456789abcdefg", 17));
        assert!(!is_hex("0123", 32));
        assert!(fixed_hex_eq("AbCdEf", "aBcDeF"));
        assert!(!fixed_hex_eq("abcdef", "abcdee"));
        assert!(!fixed_hex_eq("abc", "abcd"));
    }

    #[test]
    fn already_matches_sha256_verifies_content_and_rejects_mismatch() {
        let dir = temp_dir("staging");
        let file = dir.join("host.exe");
        assert!(!already_matches_sha256(&file, &sha256_raw(b"hello")));

        fs::write(&file, b"hello").unwrap();
        assert!(already_matches_sha256(&file, &sha256_raw(b"hello")));
        assert!(!already_matches_sha256(&file, &sha256_raw(b"world")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_install_broker_accepts_only_expected_depth_and_names() {
        let root = temp_dir("install");
        let ok_rust = root.join("Broker").join("mpt-broker.exe");
        let ok_legacy = root
            .join("v2")
            .join("Broker")
            .join("MyPowerTools.ElevatedBroker.exe");
        let bad_name = root.join("Broker").join("evil.exe");
        let bad_depth = root
            .join("a")
            .join("b")
            .join("Broker")
            .join("mpt-broker.exe");

        for p in [&ok_rust, &ok_legacy, &bad_name, &bad_depth] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"MZ").unwrap();
        }

        assert!(is_user_install_broker_under(&root, &ok_rust));
        assert!(is_user_install_broker_under(&root, &ok_legacy));
        assert!(!is_user_install_broker_under(&root, &bad_name));
        assert!(!is_user_install_broker_under(&root, &bad_depth));
        assert!(!is_inside(&root, &root.join("..").join("other.exe")));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_system_executable_rejects_traversal_and_separators() {
        assert!(resolve_system_executable("").is_err());
        assert!(resolve_system_executable("../cmd.exe").is_err());
        assert!(resolve_system_executable(r"sub\cmd.exe").is_err());
        assert!(resolve_system_executable("cmd\0.exe").is_err());
    }

    #[test]
    fn normalize_lexical_clamps_parent_traversal_at_root() {
        #[cfg(unix)]
        {
            assert_eq!(normalize_lexical(Path::new("/a/../../b")), PathBuf::from("/b"));
        }
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_lexical(Path::new(r"C:\a\..\..\b")),
                PathBuf::from(r"C:\b")
            );
        }
    }

    #[test]
    fn contains_reparse_point_within_fails_closed_outside_stop_root() {
        let stop = temp_dir("stop");
        let outside = temp_dir("outside-stop");
        assert!(contains_reparse_point_within(&stop, &outside.join("x.json")));
        assert!(!contains_reparse_point_within(&stop, &stop.join("x.json")));
        let _ = fs::remove_dir_all(&stop);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn parse_pe_subsystem_distinguishes_gui_cui_and_invalid() {
        let mut pe = vec![0u8; 256];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        let opt = 0x40 + 24;
        // PE32+ GUI
        pe[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
        pe[opt + 68..opt + 70].copy_from_slice(&IMAGE_SUBSYSTEM_WINDOWS_GUI.to_le_bytes());
        assert_eq!(parse_pe_subsystem(&pe), Some(IMAGE_SUBSYSTEM_WINDOWS_GUI));

        // PE32 CUI
        pe[opt..opt + 2].copy_from_slice(&0x010Bu16.to_le_bytes());
        pe[opt + 68..opt + 70].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(parse_pe_subsystem(&pe), Some(3));

        assert_eq!(parse_pe_subsystem(b"not-a-pe"), None);
    }

    #[test]
    fn reject_device_and_ads_paths() {
        assert!(reject_device_or_ads_path(Path::new(r"\\?\C:\foo\bar.exe")).is_err());
        assert!(reject_device_or_ads_path(Path::new(r"\\.\pipe\foo")).is_err());
        assert!(reject_device_or_ads_path(Path::new(r"C:\foo\bar.exe:stream")).is_err());
        assert!(reject_device_or_ads_path(Path::new(r"C:\foo\bar.exe")).is_ok());
    }

    #[test]
    fn resolve_sibling_broker_finds_broker_next_to_host_or_sibling_dir() {
        let root = temp_dir("sibling");
        let host_dir = root.join("Runner");
        let broker_dir = root.join("Broker");
        fs::create_dir_all(&host_dir).unwrap();
        fs::create_dir_all(&broker_dir).unwrap();
        let host_exe = host_dir.join("mpt-runner.exe");
        let broker_exe = broker_dir.join("mpt-broker.exe");
        fs::write(&host_exe, b"MZ").unwrap();
        fs::write(&broker_exe, b"MZ").unwrap();

        let found = resolve_sibling_broker_executable(&host_exe).unwrap();
        assert!(paths_equal(&found, &broker_exe));
        let _ = fs::remove_dir_all(&root);
    }
}
