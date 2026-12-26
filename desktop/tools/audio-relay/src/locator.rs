//! Installation discovery helpers ported from `AudioRelayInstallationLocator.cs`.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// Trusted Windows directories searched for AudioRelay installations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsSearchRoots {
    /// Directory containing the host executable, used for the trusted sibling
    /// `Runtimes/AudioRelay/AudioRelay.exe` and sibling portable layouts.
    pub exe_dir: Option<PathBuf>,
    pub program_files: Option<PathBuf>,
    pub program_files_x86: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub app_data: Option<PathBuf>,
    pub user_profile: Option<PathBuf>,
    pub scoop_dir: Option<PathBuf>,
}

/// Product uninstall registration entry on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductRegistration {
    pub install_location: Option<String>,
    pub display_icon: Option<String>,
    pub display_version: Option<String>,
}

/// Located AudioRelay desktop executable and version string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    pub executable_path: String,
    pub version: String,
}

/// Locates an AudioRelay installation from uninstall registrations and fallback paths.
pub fn find_installation<E, V>(
    registrations: &[ProductRegistration],
    known_executable_paths: &[String],
    mut file_exists: E,
    mut read_file_version: V,
) -> Option<Installation>
where
    E: FnMut(&str) -> bool,
    V: FnMut(&str) -> Option<String>,
{
    let mut seen = HashSet::<String>::new();
    let mut candidates = Vec::<String>::new();

    for path in registrations
        .iter()
        .flat_map(registration_candidates)
        .chain(known_executable_paths.iter().cloned())
    {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if seen.insert(key) {
            candidates.push(trimmed.to_string());
        }
    }

    for path in candidates {
        if !file_exists(&path) {
            continue;
        }
        let registered_version = registrations.iter().find_map(|reg| {
            let matches = registration_candidates(reg)
                .into_iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(&path));
            if matches {
                reg.display_version.as_deref()
            } else {
                None
            }
        });
        let file_version = read_file_version(&path);
        let version = first_non_empty(&[file_version.as_deref(), registered_version, Some("未知")]);
        return Some(Installation {
            executable_path: path,
            version,
        });
    }

    None
}

/// Returns candidate executable paths derived from a single product registration.
pub fn registration_candidates(registration: &ProductRegistration) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(icon_path) = parse_display_icon(registration.display_icon.as_deref()) {
        out.push(icon_path);
    }

    if let Some(location) = registration
        .install_location
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        out.push(join_exe_path(location, "AudioRelay.exe"));
        out.push(join_exe_path(location, "audiorelay.exe"));
    }

    out
}

/// Removes trailing `,index` and surrounding quotes from a Windows `DisplayIcon` string.
pub fn parse_display_icon(display_icon: Option<&str>) -> Option<String> {
    let raw = display_icon?.trim();
    if raw.is_empty() {
        return None;
    }

    let mut value = raw;
    if let Some(comma) = value.rfind(',')
        && comma > 0
        && value[comma + 1..].trim().parse::<i32>().is_ok()
    {
        value = value[..comma].trim();
    }

    let stripped = value.trim_matches('"').trim();
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

/// Extracts `CFBundleShortVersionString` (falling back to `CFBundleVersion`) from a macOS XML plist.
pub fn parse_info_plist_version(xml: &str) -> Option<String> {
    extract_plist_string(xml, "CFBundleShortVersionString")
        .or_else(|| extract_plist_string(xml, "CFBundleVersion"))
}

fn extract_plist_string(xml: &str, key_name: &str) -> Option<String> {
    let needle = format!("<key>{key_name}</key>");
    let start = xml.find(&needle)? + needle.len();
    let rest = xml[start..].trim_start();
    let after_open = rest.strip_prefix("<string>")?;
    let close_idx = after_open.find("</string>")?;
    let value = after_open[..close_idx].trim();
    if value.is_empty() {
        None
    } else {
        Some(decode_basic_xml_entities(value))
    }
}

/// Returns `true` if a process path or executable name matches `expected` (case-insensitive,
/// ignoring a trailing `.exe` on Windows).
pub fn matches_process_name(path_or_name: &str, expected: &str) -> bool {
    let trimmed = path_or_name.trim();
    if trimmed.is_empty() || expected.trim().is_empty() {
        return false;
    }
    let file_name = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed);
    let stem = file_name
        .strip_suffix(".exe")
        .or_else(|| file_name.strip_suffix(".EXE"))
        .unwrap_or(file_name);
    stem.eq_ignore_ascii_case(expected.trim())
}

fn decode_basic_xml_entities(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// Returns candidate paths for the parent-provided trusted sibling runtime
/// `<base_dir>/Runtimes/AudioRelay/AudioRelay.exe`.
pub fn trusted_sibling_paths(base_dir: &Path) -> Vec<String> {
    if !is_usable_root(base_dir) {
        return Vec::new();
    }
    vec![
        base_dir
            .join("Runtimes")
            .join("AudioRelay")
            .join("AudioRelay.exe")
            .to_string_lossy()
            .into_owned(),
    ]
}

/// Builds Windows candidate executable paths in discovery order:
/// trusted sibling runtime, per-user, portable, and standard installs.
pub fn windows_known_paths(roots: &WindowsSearchRoots) -> Vec<String> {
    let mut out = Vec::new();

    if let Some(exe_dir) = roots.exe_dir.as_deref() {
        out.extend(trusted_sibling_paths(exe_dir));
    }
    for base in [roots.local_app_data.as_deref(), roots.app_data.as_deref()]
        .into_iter()
        .flatten()
        .filter(|dir| is_usable_root(dir))
    {
        push_windows_exe(&mut out, base.join("Programs").join("AudioRelay"));
        push_windows_exe(&mut out, base.join("AudioRelay"));
    }
    if let Some(exe_dir) = roots.exe_dir.as_deref().filter(|dir| is_usable_root(dir)) {
        push_windows_exe(&mut out, exe_dir.join("AudioRelay"));
    }
    if let Some(scoop_dir) = roots.scoop_dir.as_deref().filter(|dir| is_usable_root(dir)) {
        push_windows_exe(&mut out, scoop_dir.join("apps").join("audiorelay").join("current"));
    }
    if let Some(user_profile) = roots
        .user_profile
        .as_deref()
        .filter(|dir| is_usable_root(dir))
    {
        push_windows_exe(
            &mut out,
            user_profile
                .join("scoop")
                .join("apps")
                .join("audiorelay")
                .join("current"),
        );
        push_windows_exe(&mut out, user_profile.join("PortableApps").join("AudioRelay"));
    }
    for base in [
        roots.program_files.as_deref(),
        roots.program_files_x86.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|dir| is_usable_root(dir))
    {
        push_windows_exe(&mut out, base.join("AudioRelay"));
        push_windows_exe(&mut out, base.join("Programs").join("AudioRelay"));
    }

    dedup_preserve_order(out)
}

/// Classifies how an AudioRelay executable path was discovered for user-facing copy.
pub fn classify_install_source(executable_path: &str, roots: &WindowsSearchRoots) -> &'static str {
    let target = normalize_for_compare(executable_path);

    if let Some(exe_dir) = roots.exe_dir.as_deref()
        && trusted_sibling_paths(exe_dir)
            .into_iter()
            .any(|candidate| normalize_for_compare(&candidate) == target)
    {
        return "bundled-runtime";
    }

    for base in [roots.local_app_data.as_deref(), roots.app_data.as_deref()]
        .into_iter()
        .flatten()
        .filter(|dir| is_usable_root(dir))
    {
        let mut candidates = Vec::new();
        push_windows_exe(&mut candidates, base.join("Programs").join("AudioRelay"));
        push_windows_exe(&mut candidates, base.join("AudioRelay"));
        if candidates
            .into_iter()
            .any(|candidate| normalize_for_compare(&candidate) == target)
        {
            return "per-user";
        }
    }

    let mut portable = Vec::new();
    if let Some(exe_dir) = roots.exe_dir.as_deref().filter(|dir| is_usable_root(dir)) {
        push_windows_exe(&mut portable, exe_dir.join("AudioRelay"));
    }
    if let Some(scoop_dir) = roots.scoop_dir.as_deref().filter(|dir| is_usable_root(dir)) {
        push_windows_exe(
            &mut portable,
            scoop_dir.join("apps").join("audiorelay").join("current"),
        );
    }
    if let Some(user_profile) = roots
        .user_profile
        .as_deref()
        .filter(|dir| is_usable_root(dir))
    {
        push_windows_exe(
            &mut portable,
            user_profile
                .join("scoop")
                .join("apps")
                .join("audiorelay")
                .join("current"),
        );
        push_windows_exe(
            &mut portable,
            user_profile.join("PortableApps").join("AudioRelay"),
        );
    }
    if portable
        .into_iter()
        .any(|candidate| normalize_for_compare(&candidate) == target)
    {
        return "portable";
    }

    for base in [
        roots.program_files.as_deref(),
        roots.program_files_x86.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|dir| is_usable_root(dir))
    {
        let mut candidates = Vec::new();
        push_windows_exe(&mut candidates, base.join("AudioRelay"));
        push_windows_exe(&mut candidates, base.join("Programs").join("AudioRelay"));
        if candidates
            .into_iter()
            .any(|candidate| normalize_for_compare(&candidate) == target)
        {
            return "standard";
        }
    }

    "registered"
}

/// Returns `true` when `path` is a local absolute Windows `.exe` path
/// without traversal segments, quotes, alternate data streams, or UNC hosts.
pub fn is_safe_windows_audiorelay_exe(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c == '"') {
        return false;
    }

    // Reject raw UNC paths (`\\server\...`) and extended UNC prefixes (`\\?\UNC\...`).
    let without_verbatim = if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        let prefix = rest.as_bytes();
        if prefix.len() >= 4 && prefix[..4].eq_ignore_ascii_case(br"UNC\") {
            return false;
        }
        rest
    } else {
        trimmed
    };

    let bytes = without_verbatim.as_bytes();
    if bytes.len() < 4
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return false;
    }

    let remainder = &without_verbatim[3..];
    if remainder.ends_with(['\\', '/']) || remainder.contains(':') {
        return false;
    }

    let segments: Vec<&str> = remainder
        .split(['\\', '/'])
        .filter(|seg| !seg.is_empty())
        .collect();
    if segments.is_empty() || segments.iter().any(|&seg| seg == ".." || seg == ".") {
        return false;
    }

    segments.last().is_some_and(|name| {
        name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".exe")
    })
}

fn is_usable_root(dir: &Path) -> bool {
    !dir.as_os_str().is_empty()
        && dir.is_absolute()
        && !dir
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

fn push_windows_exe(out: &mut Vec<String>, dir: PathBuf) {
    out.push(dir.join("AudioRelay.exe").to_string_lossy().into_owned());
}

fn dedup_preserve_order(paths: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::with_capacity(paths.len());
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        if seen.insert(path.to_ascii_lowercase()) {
            out.push(path);
        }
    }
    out
}

fn normalize_for_compare(path: &str) -> String {
    let trimmed = path.trim();
    let without_verbatim = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    without_verbatim.replace('/', "\\").to_ascii_lowercase()
}

fn join_exe_path(location: &str, exe: &str) -> String {
    if location.contains('\\') && !location.contains('/') {
        let trimmed = location.trim_end_matches('\\');
        format!("{trimmed}\\{exe}")
    } else {
        Path::new(location).join(exe).to_string_lossy().into_owned()
    }
}

fn first_non_empty(values: &[Option<&str>]) -> String {
    for value in values.iter().flatten() {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "未知".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locator_prefers_registered_executable_and_preserves_registered_version() {
        let registered = r"C:\Program Files\AudioRelay\AudioRelay.exe";
        let installation = find_installation(
            &[ProductRegistration {
                install_location: Some(r"C:\Program Files\AudioRelay".to_string()),
                display_icon: Some(format!("\"{registered}\",0")),
                display_version: Some("0.27.5".to_string()),
            }],
            &[r"C:\fallback\AudioRelay.exe".to_string()],
            |path| path.eq_ignore_ascii_case(registered),
            |_| None,
        )
        .expect("should find registered executable");

        assert_eq!(installation.executable_path, registered);
        assert_eq!(installation.version, "0.27.5");
    }

    #[test]
    fn locator_prefers_file_version_over_registered_version_and_defaults_to_unknown() {
        let reg = ProductRegistration {
            install_location: Some(r"C:\Apps\AudioRelay".to_string()),
            display_icon: None,
            display_version: Some("0.26.0".to_string()),
        };
        let found = find_installation(
            &[reg],
            &[],
            |path| path.eq_ignore_ascii_case(r"C:\Apps\AudioRelay\AudioRelay.exe"),
            |_| Some("0.27.5".to_string()),
        )
        .unwrap();
        assert_eq!(found.version, "0.27.5");

        let fallback = find_installation(
            &[],
            &[r"C:\Apps\AudioRelay\AudioRelay.exe".to_string()],
            |_| true,
            |_| Some("   ".to_string()),
        )
        .unwrap();
        assert_eq!(fallback.version, "未知");
    }

    #[test]
    fn display_icon_parser_removes_quotes_and_icon_index() {
        assert_eq!(
            parse_display_icon(Some(r#""C:\Apps\AudioRelay.exe",0"#)).as_deref(),
            Some(r"C:\Apps\AudioRelay.exe")
        );
        assert_eq!(
            parse_display_icon(Some(r"C:\Apps\AudioRelay.exe")).as_deref(),
            Some(r"C:\Apps\AudioRelay.exe")
        );
        assert_eq!(parse_display_icon(Some("   ")), None);
        assert_eq!(parse_display_icon(None), None);
    }

    #[test]
    fn registration_candidates_preserve_icon_then_install_location() {
        let reg = ProductRegistration {
            install_location: Some(r"C:\AudioRelay\".to_string()),
            display_icon: Some(r#""D:\Custom\AR.exe",-1"#.to_string()),
            display_version: None,
        };
        assert_eq!(
            registration_candidates(&reg),
            vec![
                r"D:\Custom\AR.exe".to_string(),
                r"C:\AudioRelay\AudioRelay.exe".to_string(),
                r"C:\AudioRelay\audiorelay.exe".to_string(),
            ]
        );
    }

    #[test]
    fn macos_info_plist_version_extraction_supports_short_and_bundle_version() {
        let plist = r#"
        <?xml version="1.0" encoding="UTF-8"?>
        <plist version="1.0"><dict>
            <key>CFBundleShortVersionString</key>
            <string>0.27.5</string>
            <key>CFBundleVersion</key>
            <string>275</string>
        </dict></plist>"#;
        assert_eq!(parse_info_plist_version(plist).as_deref(), Some("0.27.5"));

        let fallback = r#"
        <plist><dict>
            <key>CFBundleVersion</key><string>42</string>
        </dict></plist>"#;
        assert_eq!(parse_info_plist_version(fallback).as_deref(), Some("42"));

        let wrong_type = r#"
        <plist><dict>
            <key>CFBundleShortVersionString</key><integer>99</integer>
            <key>OtherKey</key><string>should-not-match</string>
        </dict></plist>"#;
        assert_eq!(parse_info_plist_version(wrong_type), None);
    }

    #[test]
    fn process_name_matching_handles_paths_and_exe_suffix() {
        assert!(matches_process_name(
            "/Applications/AudioRelay.app/Contents/MacOS/AudioRelay",
            "AudioRelay"
        ));
        assert!(matches_process_name(
            r"C:\Program Files\AudioRelay\audiorelay.exe",
            "AudioRelay"
        ));
        assert!(!matches_process_name(
            "/Applications/AudioRelayHelper.app/Contents/MacOS/AudioRelayHelper",
            "AudioRelay"
        ));
        assert!(!matches_process_name("", "AudioRelay"));
    }
}
