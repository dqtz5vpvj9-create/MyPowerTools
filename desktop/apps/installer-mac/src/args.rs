//! Command-line parsing and default macOS user-space paths for `mpt-installer-mac`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Parsed command-line options accepted by `mpt-installer-mac`.
///
/// Unknown arguments (for example Finder's `-psn_*` launch token) are ignored for parity
/// with the legacy `InstallerArguments.Parse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerArgs {
    /// Automatically begin applying an available update immediately after the check succeeds.
    pub auto_update: bool,
    /// OTA channel override (`stable`, `nightly`, or `local` with `--feed`).
    pub channel: Option<String>,
    /// Target `MyPowerTools.app` bundle path override.
    pub app_bundle_path: Option<PathBuf>,
    /// Explicit feed URL or absolute local feed path override.
    pub feed_url: Option<String>,
    /// Explicit product data root override.
    pub data_root: Option<PathBuf>,
    /// Explicit path to the `mpt-updater` executable.
    pub updater_path: Option<PathBuf>,
    /// Reinstall even when the installed version is equal or newer.
    pub force: bool,
    /// Permit an unsigned feed (for local/nightly verification only).
    pub allow_unsigned: bool,
    /// Do not relaunch `MyPowerTools.app` after applying an update.
    pub no_relaunch: bool,
    /// Additional process IDs that `mpt-updater` must spare while stopping the bundle.
    pub exclude_pids: Vec<u32>,
}

impl Default for InstallerArgs {
    fn default() -> Self {
        Self {
            auto_update: false,
            channel: None,
            app_bundle_path: None,
            feed_url: None,
            data_root: None,
            updater_path: None,
            force: false,
            allow_unsigned: false,
            no_relaunch: false,
            exclude_pids: Vec::new(),
        }
    }
}

impl InstallerArgs {
    /// Parses CLI arguments (excluding `argv[0]`).
    pub fn parse<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
        let mut parsed = Self::default();
        let mut index = 0;

        while index < items.len() {
            let arg = &items[index];
            let lower = arg.to_ascii_lowercase();
            let mut next_value = || -> Option<String> {
                if index + 1 < items.len() {
                    index += 1;
                    Some(items[index].clone())
                } else {
                    None
                }
            };

            match lower.as_str() {
                "--update" => parsed.auto_update = true,
                "--force" => parsed.force = true,
                "--allow-unsigned" => parsed.allow_unsigned = true,
                "--no-relaunch" | "--no-open" => parsed.no_relaunch = true,
                "--channel" => parsed.channel = normalize_text(next_value()),
                "--app" | "--app-bundle" => {
                    parsed.app_bundle_path = normalize_path(next_value());
                }
                "--feed" | "--feed-url" => parsed.feed_url = normalize_text(next_value()),
                "--data-root" => parsed.data_root = normalize_path(next_value()),
                "--updater" => parsed.updater_path = normalize_path(next_value()),
                "--exclude-pid" => {
                    if let Some(pid) = next_value().and_then(|v| v.trim().parse::<u32>().ok()) {
                        parsed.exclude_pids.push(pid);
                    }
                }
                _ => {
                    if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--channel=") {
                        parsed.channel = normalize_text(Some(val.to_owned()));
                    } else if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--app=") {
                        parsed.app_bundle_path = normalize_path(Some(val.to_owned()));
                    } else if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--app-bundle=") {
                        parsed.app_bundle_path = normalize_path(Some(val.to_owned()));
                    } else if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--feed=") {
                        parsed.feed_url = normalize_text(Some(val.to_owned()));
                    } else if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--feed-url=") {
                        parsed.feed_url = normalize_text(Some(val.to_owned()));
                    } else if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--data-root=") {
                        parsed.data_root = normalize_path(Some(val.to_owned()));
                    } else if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--updater=") {
                        parsed.updater_path = normalize_path(Some(val.to_owned()));
                    } else if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--exclude-pid=")
                        && let Ok(pid) = val.trim().parse::<u32>()
                    {
                        parsed.exclude_pids.push(pid);
                    }
                }
            }

            index += 1;
        }

        parsed
    }

    /// Resolves the target app bundle path from explicit args, an enclosing product bundle,
    /// or the platform user-space default (`~/Applications/MyPowerTools.app`).
    pub fn resolve_app_bundle_path(&self, exe_dir: Option<&Path>) -> PathBuf {
        if let Some(path) = &self.app_bundle_path {
            return path.clone();
        }
        if let Some(dir) = exe_dir
            && let Some(enclosing) = find_enclosing_product_bundle(dir)
        {
            return enclosing;
        }
        default_app_bundle_path()
    }

    /// Resolves the product data root from explicit args or the user-space default.
    pub fn resolve_data_root(&self) -> PathBuf {
        self.data_root.clone().unwrap_or_else(default_data_root)
    }

    /// Resolves the effective OTA channel (`stable` when unspecified).
    pub fn resolve_channel(&self) -> &str {
        self.channel.as_deref().unwrap_or("stable")
    }
}

/// If the installer executable resides at
/// `X.app/Contents/Resources/Installer/<Installer>.app/Contents/MacOS`, returns `X.app`.
///
/// Only accepts the enclosing bundle when `X.app/Contents/Info.plist` exists.
pub fn find_enclosing_product_bundle(base_dir: &Path) -> Option<PathBuf> {
    let trimmed = trim_trailing_separators(base_dir);
    let macos = trimmed.parent()?; // Contents
    if !equals_os(macos.file_name(), "Contents") {
        return None;
    }
    let installer_bundle = macos.parent()?; // MyPowerTools Installer.app
    if !ends_with_app_ignore_case(installer_bundle.file_name()) {
        return None;
    }
    let installer_folder = installer_bundle.parent()?; // Installer
    if !equals_os(installer_folder.file_name(), "Installer") {
        return None;
    }
    let resources = installer_folder.parent()?; // Resources
    if !equals_os(resources.file_name(), "Resources") {
        return None;
    }
    let contents = resources.parent()?; // Contents
    if !equals_os(contents.file_name(), "Contents") {
        return None;
    }
    let product = contents.parent()?; // X.app
    if !ends_with_app_ignore_case(product.file_name()) {
        return None;
    }
    let info_plist = contents.join("Info.plist");
    info_plist.is_file().then(|| product.to_path_buf())
}

/// Default macOS user-space application bundle location (`~/Applications/MyPowerTools.app`).
pub fn default_app_bundle_path() -> PathBuf {
    user_home_dir().join("Applications").join("MyPowerTools.app")
}

/// Default macOS user-space data directory (`~/Library/Application Support/MyPowerTools`).
pub fn default_data_root() -> PathBuf {
    user_home_dir()
        .join("Library")
        .join("Application Support")
        .join("MyPowerTools")
}

/// Default macOS LaunchAgents directory (`~/Library/LaunchAgents`).
pub fn default_launch_agents_root() -> PathBuf {
    user_home_dir().join("Library").join("LaunchAgents")
}

/// Default macOS logs directory (`~/Library/Logs/MyPowerTools`).
pub fn default_logs_root() -> PathBuf {
    user_home_dir()
        .join("Library")
        .join("Logs")
        .join("MyPowerTools")
}

fn user_home_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home);
    }
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return PathBuf::from(profile);
    }
    PathBuf::from(".")
}

fn normalize_text(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn normalize_path(value: Option<String>) -> Option<PathBuf> {
    let text = normalize_text(value)?;
    let path = PathBuf::from(&text);
    if path.is_absolute() {
        Some(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        Some(cwd.join(path))
    } else {
        Some(path)
    }
}

fn strip_prefix_ignore_ascii_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() {
        return None;
    }
    let head = input.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &input[prefix.len()..])
}

fn trim_trailing_separators(path: &Path) -> PathBuf {
    // Path::components normalizes trailing slashes without altering root prefixes.
    path.components().collect()
}

fn equals_os(name: Option<&OsStr>, expected: &str) -> bool {
    name.and_then(OsStr::to_str)
        .is_some_and(|value| value == expected)
}

fn ends_with_app_ignore_case(name: Option<&OsStr>) -> bool {
    name.and_then(OsStr::to_str).is_some_and(|value| {
        value
            .get(value.len().saturating_sub(4)..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".app"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "{prefix}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parses_all_flags_and_ignores_finder_psn_args() {
        let args = InstallerArgs::parse([
            "-psn_0_12345",
            "--update",
            "--channel",
            "nightly",
            "--feed=https://example.invalid/feed.json",
            "--force",
            "--allow-unsigned",
            "--no-relaunch",
            "--exclude-pid",
            "4242",
            "--exclude-pid=9001",
            "--unknown-flag",
        ]);
        assert!(args.auto_update);
        assert_eq!(args.channel.as_deref(), Some("nightly"));
        assert_eq!(
            args.feed_url.as_deref(),
            Some("https://example.invalid/feed.json")
        );
        assert!(args.force);
        assert!(args.allow_unsigned);
        assert!(args.no_relaunch);
        assert_eq!(args.exclude_pids, vec![4242, 9001]);
    }

    #[test]
    fn supports_app_bundle_and_updater_equals_syntax() {
        let temp = TempDir::new("mpt-args");
        let app = temp.0.join("MyPowerTools.app");
        let data = temp.0.join("data");
        let updater = temp.0.join("mpt-updater");
        let args = InstallerArgs::parse([
            format!("--app-bundle={}", app.display()),
            format!("--data-root={}", data.display()),
            format!("--updater={}", updater.display()),
        ]);
        assert_eq!(args.app_bundle_path.as_deref(), Some(app.as_path()));
        assert_eq!(args.data_root.as_deref(), Some(data.as_path()));
        assert_eq!(args.updater_path.as_deref(), Some(updater.as_path()));
    }

    #[test]
    fn blank_values_become_none_and_defaults_apply() {
        let args = InstallerArgs::parse(["--channel", "   ", "--feed=", "--app", ""]);
        assert_eq!(args.channel, None);
        assert_eq!(args.feed_url, None);
        assert_eq!(args.app_bundle_path, None);
        assert_eq!(args.resolve_channel(), "stable");
    }

    #[test]
    fn finds_enclosing_product_bundle_when_nested_in_resources_installer() {
        let temp = TempDir::new("mpt-enclosing");
        let product = temp.0.join("Custom PowerTools.app");
        let contents = product.join("Contents");
        let installer_macos = contents
            .join("Resources")
            .join("Installer")
            .join("MyPowerTools Installer.app")
            .join("Contents")
            .join("MacOS");
        std::fs::create_dir_all(&installer_macos).expect("create installer dir");
        assert_eq!(find_enclosing_product_bundle(&installer_macos), None);

        std::fs::write(contents.join("Info.plist"), "<plist/>").expect("write plist");
        assert_eq!(
            find_enclosing_product_bundle(&installer_macos),
            Some(product.clone())
        );

        let outside = temp.0.join("Standalone").join("Contents").join("MacOS");
        std::fs::create_dir_all(&outside).expect("create outside dir");
        assert_eq!(find_enclosing_product_bundle(&outside), None);
    }
}
