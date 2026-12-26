//! Configuration loading, strict path validation, and CLI parsing for `mpt-remap`.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Scheduled task name registered by `mpt-broker` for the interactive remapper.
pub const DEFAULT_TASK_NAME: &str = r"\MyPowerTools WinSpace Shift";

/// Compatibility filename of the protected interactive input remapper binary.
pub const HOST_FILE_NAME: &str = "MyPowerTools.InputRemapHost.exe";

/// Relative path under `<data-root>` for the Win+Space toggle JSON file.
pub const CONFIG_REL_PATH: &str = "state/tools/ime-manager/win-space-shift.json";

/// Relative path under `<data-root>` for the installed task metadata JSON file.
pub const TASK_STATE_REL_PATH: &str = "state/tools/ime-manager/win-space-shift-task.json";

/// Upper bound on toggle JSON file size (64 KiB) to guard against abusive files.
pub const MAX_CONFIG_BYTES: u64 = 64 * 1024;

/// Parsed CLI options for `mpt-remap`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemapOptions {
    pub data_root: PathBuf,
}

/// Errors returned while parsing `mpt-remap` command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    MissingOptionValue(&'static str),
    EmptyDataRoot,
    InvalidCharacterInPath,
    UnknownArgument(String),
    MissingDataRoot,
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingOptionValue(opt) => write!(f, "option {opt} requires a value"),
            Self::EmptyDataRoot => write!(f, "data root must not be empty"),
            Self::InvalidCharacterInPath => write!(f, "data root contains a NUL character"),
            Self::UnknownArgument(arg) => write!(f, "unexpected argument: {arg}"),
            Self::MissingDataRoot => write!(f, "unable to resolve default MyPowerTools data root"),
        }
    }
}

impl std::error::Error for CliError {}

/// Returns the configuration file path for a given `data_root`.
pub fn config_path_for(data_root: &Path) -> PathBuf {
    let mut path = absolutize_path(data_root);
    for segment in CONFIG_REL_PATH.split('/') {
        path.push(segment);
    }
    path
}

/// Parses `--data-root <path>` / `--data-root=<path>`, falling back to `MPT_DATA_ROOT`
/// and then `default_data_root`.
///
/// No arbitrary command surface is accepted: unknown flags or positional arguments are rejected.
pub fn parse_cli_args(
    args: &[String],
    env_data_root: Option<&str>,
    default_data_root: Option<PathBuf>,
) -> Result<RemapOptions, CliError> {
    let mut explicit_root: Option<String> = None;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if arg.eq_ignore_ascii_case("--data-root") {
            let value = args
                .get(index + 1)
                .ok_or(CliError::MissingOptionValue("--data-root"))?;
            explicit_root = Some(value.clone());
            index += 2;
        } else if let Some((flag, value)) = arg.split_once('=')
            && flag.eq_ignore_ascii_case("--data-root")
        {
            explicit_root = Some(value.to_owned());
            index += 1;
        } else {
            return Err(CliError::UnknownArgument(arg.clone()));
        }
    }

    let raw_root = if let Some(val) = explicit_root {
        val
    } else if let Some(val) = env_data_root.filter(|v| !v.trim().is_empty()) {
        val.to_owned()
    } else {
        let default = default_data_root.ok_or(CliError::MissingDataRoot)?;
        return validate_data_root_path(default);
    };

    if raw_root.trim().is_empty() {
        return Err(CliError::EmptyDataRoot);
    }
    if raw_root.contains('\0') {
        return Err(CliError::InvalidCharacterInPath);
    }

    validate_data_root_path(PathBuf::from(raw_root))
}

fn validate_data_root_path(path: PathBuf) -> Result<RemapOptions, CliError> {
    let text = path.to_string_lossy();
    if text.trim().is_empty() {
        return Err(CliError::EmptyDataRoot);
    }
    if text.contains('\0') {
        return Err(CliError::InvalidCharacterInPath);
    }
    Ok(RemapOptions {
        data_root: absolutize_path(&path),
    })
}

fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

/// Resolves the platform default `<LOCALAPPDATA>/MyPowerTools` directory.
///
/// On Windows this prefers `SHGetKnownFolderPath(FOLDERID_LocalAppData)` so forged
/// environment variables cannot redirect configuration loading.
pub fn resolve_default_data_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(local) = windows_local_app_data() {
            return Some(local.join("MyPowerTools"));
        }
        std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("MyPowerTools"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library")
                .join("Application Support")
                .join("MyPowerTools")
        })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|p| p.join("MyPowerTools"))
    }
}

#[cfg(windows)]
fn windows_local_app_data() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };

    let mut raw: *mut u16 = std::ptr::null_mut();
    // SAFETY: FOLDERID_LocalAppData is a valid static GUID; `raw` is initialized to null
    // and freed with CoTaskMemFree on success.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_LocalAppData,
            KF_FLAG_DEFAULT as u32,
            std::ptr::null_mut(),
            &mut raw,
        )
    };
    if hr != 0 || raw.is_null() {
        return None;
    }
    let mut len = 0usize;
    // SAFETY: SHGetKnownFolderPath guarantees a NUL-terminated UTF-16 buffer when hr == S_OK.
    unsafe {
        while *raw.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(raw, len);
        let os = OsString::from_wide(slice);
        CoTaskMemFree(raw.cast());
        Some(PathBuf::from(os))
    }
}

/// Returns `true` if `path` exists and is a symlink (Unix) or reparse point (Windows).
pub fn is_reparse_point(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
        };
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        match fs::symlink_metadata(path) {
            Ok(meta) => meta.file_type().is_symlink(),
            Err(_) => false,
        }
    }
}

/// Checks whether `path` or any component up to (and including) `stop_at` is a symlink
/// or Windows reparse point. Fails closed (`true`) if `path` is not inside `stop_at`.
pub fn contains_reparse_point_within(stop_at: &Path, path: &Path) -> bool {
    let norm_stop = absolutize_path(stop_at);
    let norm_path = absolutize_path(path);
    let rel_components: Vec<_> = if cfg!(windows) {
        let stop_parts: Vec<_> = norm_stop.components().collect();
        let path_parts: Vec<_> = norm_path.components().collect();
        if path_parts.len() < stop_parts.len() {
            return true;
        }
        let prefix_matches = stop_parts
            .iter()
            .zip(path_parts.iter())
            .all(|(a, b)| {
                a.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
            });
        if !prefix_matches {
            return true;
        }
        path_parts[stop_parts.len()..].to_vec()
    } else {
        let Ok(rel) = norm_path.strip_prefix(&norm_stop) else {
            return true;
        };
        rel.components().collect()
    };
    if is_reparse_point(&norm_stop) {
        return true;
    }
    let mut current = norm_stop;
    for component in rel_components {
        current.push(component.as_os_str());
        if is_reparse_point(&current) {
            return true;
        }
    }
    false
}

/// Reads the Win+Space -> Left-Shift toggle from `config_path`, rejecting any symlink or
/// reparse point strictly inside `data_root` (up to and including `config_path`).
pub fn is_win_space_shift_enabled_under(data_root: &Path, config_path: &Path) -> bool {
    if contains_reparse_point_within(data_root, config_path) {
        return false;
    }
    read_enabled_file(config_path)
}

/// Reads the Win+Space -> Left-Shift toggle from `config_path`.
///
/// Fails closed (`false`) if the file is missing, is a symlink/reparse point, exceeds
/// [`MAX_CONFIG_BYTES`], is unreadable, is not a JSON object, or does not have `"enabled": true`.
pub fn is_win_space_shift_enabled(config_path: &Path) -> bool {
    if is_reparse_point(config_path) {
        return false;
    }
    read_enabled_file(config_path)
}

fn read_enabled_file(config_path: &Path) -> bool {
    let meta = match fs::symlink_metadata(config_path) {
        Ok(m) => m,
        Err(_) => return false,
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CONFIG_BYTES {
        return false;
    }

    let file = match File::open(config_path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut contents = String::new();
    if file
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut contents)
        .is_err()
    {
        return false;
    }
    if contents.len() as u64 > MAX_CONFIG_BYTES {
        return false;
    }

    let trimmed = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
    parse_enabled_json(trimmed)
}

/// Parses the JSON object `{ "enabled": true }` strictly.
pub fn parse_enabled_json(raw: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(serde_json::Value::Object(map)) => {
            matches!(map.get("enabled"), Some(serde_json::Value::Bool(true)))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mpt-remap-tests-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parses_enabled_flag_strictly() {
        assert!(parse_enabled_json(r#"{"enabled": true}"#));
        assert!(parse_enabled_json(r#"{"enabled": true, "extra": 1}"#));
        assert!(!parse_enabled_json(r#"{"enabled": false}"#));
        assert!(!parse_enabled_json(r#"{"enabled": "true"}"#));
        assert!(!parse_enabled_json(r#"{"enabled": 1}"#));
        assert!(!parse_enabled_json(r#"{}"#));
        assert!(!parse_enabled_json(r#"[true]"#));
        assert!(!parse_enabled_json(r#"true"#));
        assert!(!parse_enabled_json(r#"not-json"#));
    }

    #[test]
    fn reads_config_file_with_bounds_and_fail_closed_defaults() {
        let dir = unique_temp_dir("config");
        let cfg = config_path_for(&dir);
        assert!(!is_win_space_shift_enabled(&cfg));

        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        fs::write(&cfg, r#"{"enabled":true}"#).unwrap();
        assert!(is_win_space_shift_enabled(&cfg));

        fs::write(&cfg, "\u{feff}{\"enabled\":true}").unwrap();
        assert!(is_win_space_shift_enabled(&cfg));

        fs::write(&cfg, r#"{"enabled":false}"#).unwrap();
        assert!(!is_win_space_shift_enabled(&cfg));

        fs::write(&cfg, "{broken").unwrap();
        assert!(!is_win_space_shift_enabled(&cfg));

        let oversized = format!(
            "{{\"enabled\":true,\"pad\":\"{}\"}}",
            "a".repeat(MAX_CONFIG_BYTES as usize)
        );
        fs::write(&cfg, oversized).unwrap();
        assert!(!is_win_space_shift_enabled(&cfg));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_symlink_config_file_when_supported() {
        let dir = unique_temp_dir("symlink");
        let real = dir.join("real.json");
        fs::write(&real, r#"{"enabled":true}"#).unwrap();
        let cfg = config_path_for(&dir);
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, &cfg).unwrap();
            assert!(!is_win_space_shift_enabled(&cfg));
        }
        #[cfg(windows)]
        {
            // Creating symlinks on Windows may require Developer Mode or elevation; skip gracefully if denied.
            if std::os::windows::fs::symlink_file(&real, &cfg).is_ok() {
                assert!(is_reparse_point(&cfg));
                assert!(!is_win_space_shift_enabled(&cfg));
                assert!(!is_win_space_shift_enabled_under(&dir, &cfg));
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_symlinked_subdirectory_and_path_outside_data_root() {
        let root = unique_temp_dir("root");
        let outside = unique_temp_dir("outside");
        let cfg_outside = outside.join("win-space-shift.json");
        fs::write(&cfg_outside, r#"{"enabled":true}"#).unwrap();

        // Path outside data root fails closed even without symlinks.
        assert!(contains_reparse_point_within(&root, &cfg_outside));
        assert!(!is_win_space_shift_enabled_under(&root, &cfg_outside));

        // Real file inside root succeeds.
        let cfg_inside = config_path_for(&root);
        fs::create_dir_all(cfg_inside.parent().unwrap()).unwrap();
        fs::write(&cfg_inside, r#"{"enabled":true}"#).unwrap();
        assert!(is_win_space_shift_enabled_under(&root, &cfg_inside));

        // Symlinked parent directory under root fails closed when supported.
        let root2 = unique_temp_dir("dirlink");
        let tools_dir = root2.join("state").join("tools");
        fs::create_dir_all(&tools_dir).unwrap();
        let link_dir = tools_dir.join("ime-manager");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &link_dir).unwrap();
            assert!(!is_win_space_shift_enabled_under(
                &root2,
                &config_path_for(&root2)
            ));
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&outside, &link_dir).is_ok() {
                assert!(!is_win_space_shift_enabled_under(
                    &root2,
                    &config_path_for(&root2)
                ));
            }
        }

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&root2);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn parses_cli_args_with_env_and_default_precedence() {
        let default = Some(PathBuf::from("C:/default-data"));
        let parsed = parse_cli_args(&[], None, default.clone()).unwrap();
        assert!(parsed.data_root.ends_with("default-data"));

        let parsed = parse_cli_args(&[], Some("C:/env-data"), default.clone()).unwrap();
        assert!(parsed.data_root.ends_with("env-data"));

        let parsed = parse_cli_args(
            &["--data-root".to_owned(), "C:/cli-data".to_owned()],
            Some("C:/env-data"),
            default.clone(),
        )
        .unwrap();
        assert!(parsed.data_root.ends_with("cli-data"));

        let parsed = parse_cli_args(
            &["--data-root=C:/eq-data".to_owned()],
            None,
            default.clone(),
        )
        .unwrap();
        assert!(parsed.data_root.ends_with("eq-data"));

        assert_eq!(
            parse_cli_args(&["--data-root".to_owned()], None, default.clone()),
            Err(CliError::MissingOptionValue("--data-root"))
        );
        assert_eq!(
            parse_cli_args(&["--data-root=".to_owned()], None, default.clone()),
            Err(CliError::EmptyDataRoot)
        );
        assert_eq!(
            parse_cli_args(&["--data-root=a\0b".to_owned()], None, default.clone()),
            Err(CliError::InvalidCharacterInPath)
        );
        assert_eq!(
            parse_cli_args(&["--exec".to_owned(), "cmd.exe".to_owned()], None, default),
            Err(CliError::UnknownArgument("--exec".to_owned()))
        );
    }
}
