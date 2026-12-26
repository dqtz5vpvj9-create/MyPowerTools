//! Platform identity, repository/data-root discovery, and safe package-relative path resolution.

use std::io;
use std::path::{Component, Path, PathBuf};

/// Returns the legacy `.NET`-compatible platform runtime identifier (`windows-x64`, `macos-arm64`, etc.).
pub fn current_platform_rid() -> &'static str {
    let os = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86") {
        "x86"
    } else if cfg!(target_arch = "arm") {
        "arm"
    } else {
        "unknown"
    };
    match (os, arch) {
        ("windows", "x64") => "windows-x64",
        ("windows", "arm64") => "windows-arm64",
        ("windows", "x86") => "windows-x86",
        ("macos", "arm64") => "macos-arm64",
        ("macos", "x64") => "macos-x64",
        ("linux", "x64") => "linux-x64",
        ("linux", "arm64") => "linux-arm64",
        ("android", "arm64") => "android-arm64",
        _ => "unknown-unknown",
    }
}

/// Returns the OS name matching `PlatformId.OperatingSystem` (`windows`, `macos`, `linux`).
pub fn current_os_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "linux"
    }
}

/// Resolves the default MyPowerTools data root (`MPT_DATA_ROOT` trimmed/expanded, or platform default).
pub fn default_data_root() -> Option<PathBuf> {
    let env_val = std::env::var(mpt_protocol::DATA_ROOT_ENV).ok();
    default_data_root_from(env_val.as_deref())
}

/// Pure helper resolving the default data root from an optional `MPT_DATA_ROOT` value.
pub fn default_data_root_from(env_data_root: Option<&str>) -> Option<PathBuf> {
    if let Some(raw) = env_data_root.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_env_vars(raw);
        let trimmed = expanded.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    mpt_protocol::AuthTokenStore::host_control().default_data_root()
}

/// Resolves an optional explicit `--data-root` flag into an absolute path.
/// Returns `None` when omitted or whitespace-only so callers fall back to `MPT_DATA_ROOT`/default.
pub fn parse_optional_data_root(explicit: Option<&str>) -> Option<PathBuf> {
    let raw = explicit.map(str::trim).filter(|s| !s.is_empty())?;
    let expanded = expand_env_vars(raw);
    let trimmed = expanded.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(make_absolute_lossy(Path::new(trimmed)))
}

/// Resolves the explicit or default MyPowerTools data root.
pub fn resolve_data_root(explicit: Option<&str>) -> io::Result<PathBuf> {
    let env_val = std::env::var(mpt_protocol::DATA_ROOT_ENV).ok();
    resolve_data_root_from(explicit, env_val.as_deref())
}

/// Pure helper resolving data root with precedence: explicit `--data-root` > `MPT_DATA_ROOT` > default.
pub fn resolve_data_root_from(
    explicit: Option<&str>,
    env_data_root: Option<&str>,
) -> io::Result<PathBuf> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_env_vars(raw);
        let trimmed = expanded.trim();
        if !trimmed.is_empty() {
            return make_absolute(Path::new(trimmed));
        }
    }
    if let Some(raw) = env_data_root.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_env_vars(raw);
        let trimmed = expanded.trim();
        if !trimmed.is_empty() {
            return make_absolute(Path::new(trimmed));
        }
    }
    mpt_protocol::AuthTokenStore::host_control()
        .default_data_root()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "could not determine default data root",
            )
        })
}

/// Validates an identifier using the same rule as `mpt_catalog::safe_id`.
pub fn is_core_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && id
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || b"-._".contains(&v))
}

/// Locates the repository or installation root starting from `start`.
pub fn find_repository_root(start: &Path) -> PathBuf {
    let mut current = Some(start);
    while let Some(dir) = current {
        if dir.join("MyPowerTools.slnx").is_file() {
            return dir.to_path_buf();
        }
        if dir.join("modules").is_dir() && dir.join("schemas").is_dir() {
            return dir.to_path_buf();
        }
        current = dir.parent();
    }
    std::env::current_dir().unwrap_or_else(|_| start.to_path_buf())
}

/// Resolves a portable package-relative path strictly inside `root`, rejecting absolute paths,
/// Windows drive/stream colons, `..` traversal, and symlinks on any descendant component.
pub fn resolve_package_relative(root: &Path, relative_path: &str) -> Result<PathBuf, String> {
    if relative_path.trim().is_empty() {
        return Err("A path inside the package directory is required.".to_owned());
    }
    let normalized = relative_path.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains(':') || normalized.contains('\0') {
        return Err("A relative path inside the package directory is required.".to_owned());
    }

    let abs_root = lexically_normalize(&make_absolute_lossy(root));
    let mut candidate = abs_root.clone();
    let mut has_component = false;

    for component in Path::new(&normalized).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                candidate.push(part);
                has_component = true;
            }
            Component::ParentDir => {
                if !candidate.pop() || !candidate.starts_with(&abs_root) {
                    return Err("Path escapes package directory.".to_owned());
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("A relative path inside the package directory is required.".to_owned());
            }
        }
    }

    if !has_component || candidate == abs_root || !candidate.starts_with(&abs_root) {
        return Err("Path escapes package directory.".to_owned());
    }

    // Reject symlinks/reparse points on every descendant component below the supplied root.
    let rel = candidate
        .strip_prefix(&abs_root)
        .map_err(|_| "Path escapes package directory.".to_owned())?;
    let mut cursor = abs_root;
    for part in rel.components() {
        if let Component::Normal(name) = part {
            cursor.push(name);
            match std::fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) {
                        return Err(
                            "Symbolic links are not allowed inside a package directory path."
                                .to_owned(),
                        );
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                Err(_) => break,
            }
        }
    }

    Ok(candidate)
}

#[cfg(windows)]
fn is_windows_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Converts a relative path to absolute without requiring it to exist.
pub fn make_absolute(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(lexically_normalize(path))
    } else {
        Ok(lexically_normalize(&std::env::current_dir()?.join(path)))
    }
}

/// Converts a relative path to absolute, falling back to the input path if `current_dir` fails.
pub fn make_absolute_lossy(path: &Path) -> PathBuf {
    make_absolute(path).unwrap_or_else(|_| lexically_normalize(path))
}

/// Normalizes `.` and `..` segments lexically without touching the filesystem.
pub fn lexically_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Case-insensitive path comparison key (preserves exact case on Unix except when deduping
/// tool discovery roots to match legacy `StringComparer.OrdinalIgnoreCase`).
pub fn path_dedup_key(path: &Path) -> String {
    let normalized = lexically_normalize(path)
        .to_string_lossy()
        .replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// Expands `%VAR%` (Windows-style) and `${VAR}` (Unix-style) environment variable references.
pub fn expand_env_vars(input: &str) -> String {
    let after_percent = expand_delimited(input, "%", "%");
    expand_delimited(&after_percent, "${", "}")
}

fn expand_delimited(input: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + open.len()..];
        if let Some(end) = after_open.find(close) {
            let var_name = &after_open[..end];
            if !var_name.is_empty()
                && var_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                if let Ok(val) = std::env::var(var_name) {
                    out.push_str(&val);
                    rest = &after_open[end + close.len()..];
                    continue;
                }
            }
        }
        out.push_str(open);
        rest = after_open;
    }
    out.push_str(rest);
    out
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
            "mpt-cli-paths-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolve_package_relative_blocks_escapes_and_colons() {
        let root = unique_temp_dir("rel");
        assert!(resolve_package_relative(&root, "../secret").is_err());
        assert!(resolve_package_relative(&root, "sub/../../secret").is_err());
        assert!(resolve_package_relative(&root, "/etc/passwd").is_err());
        assert!(resolve_package_relative(&root, "C:\\Windows\\win.ini").is_err());
        assert!(resolve_package_relative(&root, "file.txt:stream").is_err());
        assert!(resolve_package_relative(&root, ".").is_err());
        let ok = resolve_package_relative(&root, "ui\\tool.json").unwrap();
        assert!(ok.ends_with(Path::new("ui").join("tool.json")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn data_root_precedence_and_safe_id_match_core_contracts() {
        let explicit = resolve_data_root_from(Some(" /tmp/explicit "), Some("/tmp/env")).unwrap();
        assert!(explicit.ends_with(Path::new("tmp").join("explicit")));

        let from_env = resolve_data_root_from(Some("   "), Some(" /tmp/env ")).unwrap();
        assert!(from_env.ends_with(Path::new("tmp").join("env")));

        assert_eq!(parse_optional_data_root(Some("   ")), None);
        assert!(parse_optional_data_root(Some("/tmp/custom")).is_some());

        assert!(is_core_safe_id("ddns.service"));
        assert!(is_core_safe_id("runner.shortcuts"));
        assert!(is_core_safe_id("abc-123_XYZ"));
        for bad in ["", ".hidden", "trail.", "a..b", "a/b", "a\\b", "a:b", "a b"] {
            assert!(!is_core_safe_id(bad), "expected invalid: {bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_package_relative_rejects_symlinks() {
        let root = unique_temp_dir("sym");
        let outside = unique_temp_dir("outside");
        let target = outside.join("secret.json");
        std::fs::write(&target, "{}").unwrap();
        let link = root.join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(resolve_package_relative(&root, "link.json").is_err());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
