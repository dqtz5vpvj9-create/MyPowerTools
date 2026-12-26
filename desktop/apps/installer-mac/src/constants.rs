//! Canonical macOS identities, Rust binary names, and OTA feed constants.
//!
//! Legacy macOS 12 (.NET) and Windows x64 feed names are preserved here solely to reject
//! collisions and keep existing released clients safe from macOS 13+ Rust payloads.

/// GitHub repository hosting MyPowerTools releases and OTA feeds.
pub const REPOSITORY: &str = "dqtz5vpvj9-create/MyPowerTools";

/// Trusted Ed25519 public key (hex) matching `ota-history/ota-signing-public-key.txt`.
pub const EMBEDDED_PUBLIC_KEY_HEX: &str =
    "0288efe271c9788b64eca7788fb074da696a08c890fb534ddef549a8648a1b4a";

/// Product display and manifest name.
pub const PRODUCT_NAME: &str = "MyPowerTools";

/// Minimum macOS version for the Rust + CPUI 0.4.3 desktop release.
pub const MIN_MACOS_VERSION: &str = "13.0";

/// Minimum macOS version of legacy .NET clients that remain on `osx-*` feeds.
pub const LEGACY_MACOS_MIN_VERSION: &str = "12.0";

/// OTA channel feed JSON schema version.
pub const FEED_SCHEMA_VERSION: u64 = 1;

/// OTA channel feed document `kind`.
pub const FEED_KIND: &str = "mypowertools-ota-channel-feed";

/// OTA file manifest document `kind`.
pub const MANIFEST_KIND: &str = "mypowertools-ota-file-manifest";

/// Outer application bundle identifier.
pub const BUNDLE_IDENTIFIER: &str = "com.mypowertools.desktop";

/// Standalone installer application bundle identifier.
pub const INSTALLER_BUNDLE_IDENTIFIER: &str = "com.mypowertools.installer";

/// Preserved helper bundle identifiers.
pub const SHELL_HELPER_BUNDLE_ID: &str = "com.mypowertools.shell";
pub const RUNNER_HELPER_BUNDLE_ID: &str = "com.mypowertools.runner";
pub const SERVICE_MANAGER_HELPER_BUNDLE_ID: &str = "com.mypowertools.servicemanager";
pub const REMOTE_NOTIFICATIONS_HELPER_BUNDLE_ID: &str = "com.mypowertools.remote-notifications";
pub const WEB_HELPER_BUNDLE_ID: &str = "com.mypowertools.web";

/// Activation URL scheme owned strictly by the outer `MyPowerTools.app`.
pub const ACTIVATION_URL_SCHEME: &str = "mypowertools";

/// LaunchAgent labels managed during install/upgrade/rollback.
pub const SERVICE_MANAGER_LABEL: &str = "com.mypowertools.servicemanager";
pub const RUNNER_LABEL: &str = "com.mypowertools.runner";
pub const AUTOSTART_LABEL_PREFIX: &str = "com.mypowertools.autostart.";

/// LaunchAgent labels in the exact install order used by the legacy macOS installer.
pub const AGENT_LABELS: [&str; 2] = [SERVICE_MANAGER_LABEL, RUNNER_LABEL];

/// Default Runner HostControl Unix domain socket file name under the per-user temp directory.
pub const RUNNER_SOCKET_FILE_NAME: &str = "mypowertools.runner.hostcontrol.sock";

/// System Launch Services registration utility path on macOS.
pub const LS_REGISTER_PATH: &str =
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// All eight Rust binaries produced by the desktop rewrite (including `mpt-capture`,
/// built with `cargo build -p mpt-screenshot --features capture-bin --bin mpt-capture`).
pub const RUST_BINARIES: [&str; 8] = [
    "MyPowerTools",
    "mpt-core",
    "mpt",
    "mpt-transfer-mcp",
    "mpt-web",
    "mpt-capture",
    "mpt-updater",
    "mpt-installer-mac",
];

/// Product executables required inside `MyPowerTools.app` (relative to the bundle root).
///
/// Colocated binaries under `Contents/MacOS/` satisfy:
/// - `desktop/apps/desktop/src/external.rs::sibling` (`mpt-core`, `mpt-web`, `mpt-updater`, `mpt-capture`)
/// - `desktop/apps/core/src/runtime.rs::launch` (`MyPowerTools`)
/// - `desktop/tools/screenshot/src/backend.rs::locate_capture_binary` (`mpt-capture`)
/// while `Cli/` and `Helpers/*.app` preserve CLI discovery and macOS helper identities.
pub const REQUIRED_APP_EXECUTABLES: [&str; 10] = [
    "Contents/MacOS/MyPowerTools",
    "Contents/MacOS/mpt-core",
    "Contents/MacOS/mpt-web",
    "Contents/MacOS/mpt-updater",
    "Contents/MacOS/mpt-capture",
    "Contents/MacOS/Cli/mpt",
    "Contents/MacOS/Cli/mpt-updater",
    "Contents/MacOS/Cli/mpt-transfer-mcp",
    "Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/mpt-core",
    "Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/MacOS/mpt-web",
];

/// Payload directories required inside `MyPowerTools.app` (relative to the bundle root).
pub const REQUIRED_APP_DIRECTORIES: [&str; 2] =
    ["Contents/MacOS/modules", "Contents/MacOS/ServiceUnits"];

/// Executables required inside the standalone `MyPowerTools Installer.app`.
pub const REQUIRED_INSTALLER_EXECUTABLES: [&str; 2] = [
    "Contents/MacOS/mpt-installer-mac",
    "Contents/MacOS/mpt-updater",
];

/// Marker file placed under `Contents/MacOS/ServiceUnits/` when `mpt-core` hosts services.
pub const RUNNER_HOSTED_MARKER: &str = "ServiceUnits/runner-hosted";

/// Legacy .NET runtime and host artifact markers forbidden inside macOS 13+ Rust bundles.
pub const FORBIDDEN_LEGACY_NAMES: [&str; 13] = [
    "dotnet-runtime",
    "libhostfxr.dylib",
    "libcoreclr.dylib",
    "libclrjit.dylib",
    "libhostpolicy.dylib",
    "System.Private.CoreLib.dll",
    "MyPowerTools.Shell.Avalonia",
    "MyPowerTools.Runner",
    "MyPowerTools.ServiceManager",
    "MyPowerTools.Cli",
    "MyPowerToolsInstaller",
    "RemoteNotifications.Service",
    "MPTAndroidTools.Runtime",
];

/// File extensions belonging exclusively to legacy .NET payloads.
pub const FORBIDDEN_LEGACY_EXTENSIONS: [&str; 4] =
    [".dll", ".pdb", ".runtimeconfig.json", ".deps.json"];

/// Legacy feed names reserved for Windows and macOS 12 (.NET) clients.
pub const LEGACY_WINDOWS_FEED_INFIX: &str = "win-x64";
pub const LEGACY_MACOS12_ARM64_RID: &str = "osx-arm64";
pub const LEGACY_MACOS12_X64_RID: &str = "osx-x64";

/// Feed platform prefix for the new Rust macOS 13+ release line.
pub const MACOS13_FEED_PREFIX: &str = "macos13";

/// Installer window dimensions matching the legacy macOS installer.
pub const WINDOW_TITLE: &str = "MyPowerTools 安装器";
pub const WINDOW_WIDTH: f32 = 460.0;
pub const WINDOW_HEIGHT: f32 = 320.0;

/// Delay before automatically closing the installer window after a successful install/update.
pub const AUTO_CLOSE_DELAY_SECS: u64 = 2;

/// Expected macOS `PkgInfo` content (8 bytes, no newline).
pub const PKG_INFO_CONTENT: &str = "APPL????";

/// Relative path to the sealed Ed25519 public key inside a macOS bundle.
pub const BUNDLE_PUBLIC_KEY_REL_PATH: &str = "Contents/Resources/ota-signing-public-key.txt";

/// Relative path to `PkgInfo` inside a macOS bundle.
pub const PKG_INFO_REL_PATH: &str = "Contents/PkgInfo";

/// Hardened-runtime entitlement keys required only by legacy .NET/CoreCLR hosts.
pub const FORBIDDEN_LEGACY_ENTITLEMENTS: [&str; 3] = [
    "com.apple.security.cs.allow-jit",
    "com.apple.security.cs.allow-unsigned-executable-memory",
    "com.apple.security.cs.disable-library-validation",
];

/// State directory name inside `data_root`.
pub const OTA_STATE_DIR: &str = "ota-state";

/// Filename written when both an install/update and its rollback fail.
pub const ROLLBACK_FAILED_FILE: &str = "ROLLBACK-FAILED.txt";

/// File name recording the currently installed release metadata.
pub const INSTALLED_RELEASE_FILE: &str = "installed-release.json";

/// File name recording the installed file manifest inside `ota-state`.
pub const INSTALLED_MANIFEST_FILE: &str = "installed-files.manifest.json";

/// File name storing the pinned OTA public key inside `ota-state`.
pub const OTA_PUBLIC_KEY_FILE: &str = "ota-signing-public-key.txt";

/// File name recording the last check result inside `ota-state`.
pub const LAST_CHECK_FILE: &str = "last-check.json";

/// File name recording the last update result inside `ota-state`.
pub const LAST_UPDATE_FILE: &str = "last-update.json";

/// File name recording the last health check result inside `ota-state`.
pub const HEALTH_CHECK_FILE: &str = "health-check.json";
