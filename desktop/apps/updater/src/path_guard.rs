use std::path::{Component, Path, PathBuf};

use crate::error::{Result, UpdaterError};

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Normalizes a portable package/manifest relative path using `/` separators and
/// rejects absolute paths, traversals, drive letters, alternate data streams,
/// empty segments, control characters, trailing dots/spaces, and Windows reserved names.
pub fn normalize_relative_path(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.trim().is_empty() {
        return Err(UpdaterError::UnsafePath(
            "relative path must not be empty".to_owned(),
        ));
    }
    if raw.contains('\0') {
        return Err(UpdaterError::UnsafePath(format!(
            "path contains NUL byte: {raw:?}"
        )));
    }
    if raw.bytes().any(|b| b < 0x20) {
        return Err(UpdaterError::UnsafePath(format!(
            "path contains control character: {raw:?}"
        )));
    }

    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains(':') {
        return Err(UpdaterError::UnsafePath(format!(
            "absolute or drive-qualified path is forbidden: '{raw}'"
        )));
    }

    let mut clean = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(UpdaterError::UnsafePath(format!(
                "unsafe path segment in '{raw}'"
            )));
        }
        if segment.ends_with(' ') || segment.ends_with('.') {
            return Err(UpdaterError::UnsafePath(format!(
                "segment cannot end with space or dot in '{raw}'"
            )));
        }
        if segment
            .chars()
            .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(UpdaterError::UnsafePath(format!(
                "segment contains invalid Windows filename character in '{raw}'"
            )));
        }
        let stem = segment.split('.').next().unwrap_or(segment);
        if WINDOWS_RESERVED_NAMES
            .iter()
            .any(|reserved| reserved.eq_ignore_ascii_case(stem))
        {
            return Err(UpdaterError::UnsafePath(format!(
                "Windows reserved device name '{segment}' in '{raw}'"
            )));
        }
        clean.push(segment);
    }

    if clean.is_empty() {
        return Err(UpdaterError::UnsafePath(format!(
            "empty relative path: '{raw}'"
        )));
    }

    Ok(clean.join("/"))
}

/// Validates a single asset file name (no directory separators, no traversal).
pub fn validate_asset_filename(name: &str) -> Result<String> {
    let normalized = normalize_relative_path(name)?;
    if normalized.contains('/') {
        return Err(UpdaterError::UnsafePath(format!(
            "asset name must not contain directory separators: '{name}'"
        )));
    }
    Ok(normalized)
}

/// Validates a package identifier matching legacy `PackageStore.ResolvePackageTarget`.
pub fn validate_package_id(package_id: &str) -> Result<String> {
    if package_id.is_empty() || package_id.trim().is_empty() {
        return Err(UpdaterError::UnsafePath(
            "package id must be a non-empty directory name".to_owned(),
        ));
    }
    if package_id != package_id.trim().trim_end_matches('.') {
        return Err(UpdaterError::UnsafePath(format!(
            "package id cannot have surrounding whitespace or trailing dots: '{package_id}'"
        )));
    }
    validate_asset_filename(package_id)
}

/// Normalizes a path lexically (resolving `.` and `..` without touching disk)
/// while never popping past a root directory or drive prefix.
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Canonicalizes a path if it exists, otherwise normalizes the nearest existing ancestor
/// and appends the remaining suffix lexically.
pub fn resolve_path_preserving_missing(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };

    let mut suffix = Vec::new();
    let mut cursor = abs.as_path();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(cursor) {
            let mut result = canonical;
            for part in suffix.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        match (cursor.file_name(), cursor.parent()) {
            (Some(name), Some(parent)) => {
                suffix.push(name.to_os_string());
                cursor = parent;
            }
            _ => return lexical_normalize(&abs),
        }
    }
}

/// Returns `true` when `child` is strictly inside `parent` on a directory boundary.
/// Case-insensitive on Windows, ordinal on Unix.
pub fn is_strictly_inside(parent: &Path, child: &Path) -> bool {
    let parent_norm = lexical_normalize(parent);
    let child_norm = lexical_normalize(child);
    let mut p_iter = parent_norm.components();
    let mut c_iter = child_norm.components();

    loop {
        match (p_iter.next(), c_iter.next()) {
            (Some(p), Some(c)) => {
                if !components_equal(p, c) {
                    return false;
                }
            }
            (None, Some(_)) => return true,
            (None, None) | (Some(_), None) => return false,
        }
    }
}

/// Returns `true` when `left` and `right` refer to the same lexical path.
pub fn paths_equal(left: &Path, right: &Path) -> bool {
    let l = lexical_normalize(left);
    let r = lexical_normalize(right);
    let mut li = l.components();
    let mut ri = r.components();
    loop {
        match (li.next(), ri.next()) {
            (Some(a), Some(b)) => {
                if !components_equal(a, b) {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn components_equal(a: Component<'_>, b: Component<'_>) -> bool {
    if cfg!(windows) {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

/// Checks whether `path` itself is a symlink (or reparse point on Windows).
pub fn is_symlink_entry(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                meta.file_type().is_symlink()
                    || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            }
            #[cfg(not(windows))]
            {
                meta.file_type().is_symlink()
            }
        })
        .unwrap_or(false)
}

/// Resolves a portable relative path strictly inside `root` without following any
/// symlink/reparse-point descendant under `root` (matching `PackagePath.Resolve`).
pub fn resolve_inside_root(root: &Path, raw_relative: &str) -> Result<PathBuf> {
    let normalized = normalize_relative_path(raw_relative)?;
    let root_norm = lexical_normalize(root);
    let mut current = root_norm.clone();

    for segment in normalized.split('/') {
        current.push(segment);
        if is_symlink_entry(&current) {
            return Err(UpdaterError::UnsafePath(format!(
                "symbolic links are not allowed inside '{}': '{}'",
                root_norm.display(),
                normalized
            )));
        }
    }

    if !is_strictly_inside(&root_norm, &current) {
        return Err(UpdaterError::UnsafePath(format!(
            "path escapes root '{}': '{raw_relative}'",
            root_norm.display()
        )));
    }

    Ok(current)
}

/// Returns `true` when `path` is a filesystem root (e.g. `/` or `C:\`).
pub fn is_filesystem_root(path: &Path) -> bool {
    let norm = lexical_normalize(path);
    norm.parent().is_none()
}

/// Validates install/data/package path relationships before any mutation occurs.
pub fn validate_install_layout_paths(
    install_root: &Path,
    data_root: &Path,
    package_root: Option<&Path>,
) -> Result<()> {
    if !install_root.is_absolute() {
        return Err(UpdaterError::UnsafePath(format!(
            "install root must be an absolute path: '{}'",
            install_root.display()
        )));
    }
    if !data_root.is_absolute() {
        return Err(UpdaterError::UnsafePath(format!(
            "data root must be an absolute path: '{}'",
            data_root.display()
        )));
    }
    if is_filesystem_root(install_root) {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to use filesystem root as install root: '{}'",
            install_root.display()
        )));
    }
    if is_filesystem_root(data_root) {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to use filesystem root as data root: '{}'",
            data_root.display()
        )));
    }
    if is_symlink_entry(install_root) {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to replace symbolic link install root: '{}'",
            install_root.display()
        )));
    }
    if is_symlink_entry(data_root) {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to use symbolic link data root: '{}'",
            data_root.display()
        )));
    }

    let install_resolved = resolve_path_preserving_missing(install_root);
    let data_resolved = resolve_path_preserving_missing(data_root);

    if paths_equal(&install_resolved, &data_resolved)
        || is_strictly_inside(&install_resolved, &data_resolved)
        || is_strictly_inside(&data_resolved, &install_resolved)
    {
        return Err(UpdaterError::UnsafePath(format!(
            "install root ('{}') and data root ('{}') must be disjoint directories",
            install_root.display(),
            data_root.display()
        )));
    }

    if let Some(pkg) = package_root {
        let pkg_resolved = resolve_path_preserving_missing(pkg);
        if paths_equal(&install_resolved, &pkg_resolved)
            || is_strictly_inside(&pkg_resolved, &install_resolved)
        {
            return Err(UpdaterError::UnsafePath(format!(
                "install root ('{}') must be outside package root ('{}')",
                install_root.display(),
                pkg.display()
            )));
        }
    }

    Ok(())
}

/// Validates a path before destructive removal (uninstall or data purge).
pub fn validate_safe_removal_target(
    path: &Path,
    expected_leaf: &str,
    protected_roots: &[PathBuf],
    allow_custom_leaf: bool,
) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(UpdaterError::UnsafePath(format!(
            "removal target must be an absolute path: '{}'",
            path.display()
        )));
    }

    let norm = lexical_normalize(path);
    if is_filesystem_root(&norm) {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to remove filesystem root '{}'",
            norm.display()
        )));
    }
    if is_symlink_entry(&norm) {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to follow/remove symbolic link '{}'",
            norm.display()
        )));
    }

    for protected in protected_roots {
        if protected.as_os_str().is_empty() {
            continue;
        }
        let p_norm = lexical_normalize(protected);
        if paths_equal(&norm, &p_norm) {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing to remove protected root '{}'",
                norm.display()
            )));
        }
    }

    let leaf = norm
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !allow_custom_leaf && !leaf.eq_ignore_ascii_case(expected_leaf) {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to remove '{}' because leaf directory '{}' is not '{}'; pass --force for an explicit custom path",
            norm.display(),
            leaf,
            expected_leaf
        )));
    }

    Ok(norm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_rejects_unsafe_relative_paths() {
        assert_eq!(
            normalize_relative_path("a\\b\\c.exe").expect("ok"),
            "a/b/c.exe"
        );
        for bad in [
            "",
            "   ",
            "/etc/passwd",
            "\\windows\\system32",
            "C:/foo",
            "a/../b",
            "../escape",
            "./file",
            "a//b",
            "dir/",
            "CON.txt",
            "sub/nul",
            "bad.",
            "bad ",
            "bad:stream",
            "bad\0name",
            "wild*card",
        ] {
            assert!(
                normalize_relative_path(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn validates_package_ids() {
        assert_eq!(
            validate_package_id("paste-image").expect("valid"),
            "paste-image"
        );
        for bad in ["", ".", "..", "a/b", "a\\b", "pkg.", " pkg", "a:b", "CON"] {
            assert!(
                validate_package_id(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_overlapping_install_and_data_roots() {
        let dir = tempfile::tempdir().expect("tempdir");
        let install = dir.path().join("app");
        let data = dir.path().join("data");
        let nested_data = install.join("data");
        let pkg = dir.path().join("pkg");
        let nested_install = pkg.join("installed");

        assert!(validate_install_layout_paths(&install, &data, Some(&pkg)).is_ok());
        assert!(validate_install_layout_paths(&install, &install, None).is_err());
        assert!(validate_install_layout_paths(&install, &nested_data, None).is_err());
        assert!(validate_install_layout_paths(&nested_install, &data, Some(&pkg)).is_err());
    }

    #[test]
    fn validates_safe_removal_targets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let protected = vec![dir.path().to_path_buf()];
        let good = dir.path().join("MyPowerTools");
        let custom = dir.path().join("CustomDir");

        assert!(validate_safe_removal_target(&good, "MyPowerTools", &protected, false).is_ok());
        assert!(validate_safe_removal_target(&custom, "MyPowerTools", &protected, false).is_err());
        assert!(validate_safe_removal_target(&custom, "MyPowerTools", &protected, true).is_ok());
        assert!(
            validate_safe_removal_target(dir.path(), "MyPowerTools", &protected, true).is_err()
        );
        assert!(
            validate_safe_removal_target(
                Path::new("relative/MyPowerTools"),
                "MyPowerTools",
                &[],
                false
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_inside_root_blocks_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let link = dir.path().join("escape");
        std::os::unix::fs::symlink(outside.path(), &link).expect("symlink");
        assert!(resolve_inside_root(dir.path(), "escape/file.txt").is_err());
    }
}
