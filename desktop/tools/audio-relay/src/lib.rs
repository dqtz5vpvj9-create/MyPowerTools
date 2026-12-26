//! AudioRelay tool backend and optional CPUI view for MyPowerTools.

/// Official AudioRelay downloads page URL.
pub const DOWNLOADS_URL: &str = "https://audiorelay.net/downloads";

/// Official guide URL for streaming PC audio to a phone.
pub const SEND_AUDIO_GUIDE_URL: &str =
    "https://audiorelay.net/docs/windows/stream-audio-from-your-pc-to-your-phone";

/// Official guide URL for using a phone as a PC microphone.
pub const MICROPHONE_GUIDE_URL: &str =
    "https://audiorelay.net/docs/windows/use-your-phone-as-a-mic-for-windows";

/// Trusted Windows Settings URI for built-in audio output and device selection.
pub const WINDOWS_SOUND_SETTINGS_URI: &str = "ms-settings:sound";

/// Trusted Windows Settings URI for built-in Bluetooth pairing and device settings.
pub const WINDOWS_BLUETOOTH_SETTINGS_URI: &str = "ms-settings:bluetooth";

/// Tool and module identifier preserved from the legacy manifest.
pub const TOOL_ID: &str = "audio-relay";

#[cfg(feature = "backend")]
pub mod locator;

#[cfg(feature = "backend")]
mod platform;

#[cfg(feature = "ui")]
pub mod ui;

#[cfg(feature = "backend")]
const SUPPORTED_COMMANDS: &[&str] = &[
    "audio-relay.health",
    "audio-relay.snapshot",
    "audio-relay.launch",
    "audio-relay.open-sound-settings",
    "audio-relay.open-bluetooth-settings",
    "audio-relay.open-downloads",
    "audio-relay.open-send-audio-guide",
    "audio-relay.open-microphone-guide",
];

#[cfg(all(feature = "backend", windows))]
pub(crate) fn is_allowed_external_or_settings_uri(uri: &str) -> bool {
    matches!(
        uri,
        DOWNLOADS_URL
            | SEND_AUDIO_GUIDE_URL
            | MICROPHONE_GUIDE_URL
            | WINDOWS_SOUND_SETTINGS_URI
            | WINDOWS_BLUETOOTH_SETTINGS_URI
    )
}

/// Executes a legacy AudioRelay command against the supplied data root.
///
/// AudioRelay does not persist local state or perform network requests during
/// snapshot/health queries. Launch and browser navigation only run when the
/// user explicitly invokes the corresponding command.
#[cfg(feature = "backend")]
pub async fn execute(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let _ = root;
    let ops = platform::NativeOps;
    execute_with_ops(command, &args, &ops)
}

#[cfg(feature = "backend")]
fn execute_with_ops(
    command: &str,
    args: &serde_json::Value,
    ops: &dyn platform::SystemOps,
) -> anyhow::Result<serde_json::Value> {
    if !SUPPORTED_COMMANDS.contains(&command) {
        anyhow::bail!("未知命令 '{command}'。");
    }

    match args {
        serde_json::Value::Null => {}
        serde_json::Value::Object(map) if map.is_empty() => {}
        _ => anyhow::bail!("命令 '{command}' 不接受参数。"),
    }

    match command {
        "audio-relay.health" | "audio-relay.snapshot" => Ok(build_snapshot(ops)),
        "audio-relay.launch" => {
            if !ops.launch_supported() {
                anyhow::bail!("AudioRelay 桌面启动当前只支持 Windows 和 macOS。");
            }
            let installation = ops
                .find_installation()
                .ok_or_else(|| anyhow::anyhow!(missing_launch_message(ops.local_settings_supported())))?;
            ops.launch_executable(&installation.executable_path)?;
            let mut snapshot = build_snapshot(ops);
            if let Some(map) = snapshot.as_object_mut() {
                map.insert("launched".to_string(), serde_json::Value::Bool(true));
            }
            Ok(snapshot)
        }
        "audio-relay.open-sound-settings" => {
            open_local_settings_uri(ops, WINDOWS_SOUND_SETTINGS_URI)
        }
        "audio-relay.open-bluetooth-settings" => {
            open_local_settings_uri(ops, WINDOWS_BLUETOOTH_SETTINGS_URI)
        }
        "audio-relay.open-downloads" => open_allowed_url(ops, DOWNLOADS_URL),
        "audio-relay.open-send-audio-guide" => open_allowed_url(ops, SEND_AUDIO_GUIDE_URL),
        "audio-relay.open-microphone-guide" => open_allowed_url(ops, MICROPHONE_GUIDE_URL),
        _ => anyhow::bail!("未知命令 '{command}'。"),
    }
}

#[cfg(feature = "backend")]
fn missing_launch_message(local_settings_supported: bool) -> &'static str {
    if local_settings_supported {
        "未找到 AudioRelay。可先使用 Windows 声音输出或蓝牙配对设置；如需要通过可选第三方应用与手机互传音频，可在准备就绪后点击“刷新状态”再启动。"
    } else {
        "未找到 AudioRelay。该应用为可选第三方应用，可在准备就绪后点击“刷新状态”再启动。"
    }
}

#[cfg(feature = "backend")]
fn open_local_settings_uri(
    ops: &dyn platform::SystemOps,
    uri: &str,
) -> anyhow::Result<serde_json::Value> {
    if !ops.local_settings_supported() {
        anyhow::bail!("Windows 系统声音与蓝牙设置仅在 Windows 上可用。");
    }
    if !matches!(
        uri,
        WINDOWS_SOUND_SETTINGS_URI | WINDOWS_BLUETOOTH_SETTINGS_URI
    ) {
        anyhow::bail!("不允许打开未登记的系统设置。");
    }
    ops.open_url(uri)?;
    Ok(serde_json::json!({
        "openedUrl": uri,
        "openedLocalUtility": true,
    }))
}

#[cfg(feature = "backend")]
fn open_allowed_url(
    ops: &dyn platform::SystemOps,
    url: &str,
) -> anyhow::Result<serde_json::Value> {
    if !matches!(
        url,
        DOWNLOADS_URL | SEND_AUDIO_GUIDE_URL | MICROPHONE_GUIDE_URL
    ) {
        anyhow::bail!("不允许打开未登记的链接。");
    }
    ops.open_url(url)?;
    Ok(serde_json::json!({
        "openedUrl": url,
    }))
}

#[cfg(feature = "backend")]
fn build_snapshot(ops: &dyn platform::SystemOps) -> serde_json::Value {
    let platform_name = ops.platform_name();
    let installation = ops.find_installation();
    let process_ids = ops.running_process_ids();
    let local_settings_supported = ops.local_settings_supported();
    let install_source = installation
        .as_ref()
        .and_then(|item| ops.classify_install_source(&item.executable_path));

    serde_json::json!({
        "platform": platform_name,
        "installed": installation.is_some(),
        "running": !process_ids.is_empty(),
        "processIds": process_ids,
        "version": installation.as_ref().map(|item| item.version.as_str()),
        "executablePath": installation.as_ref().map(|item| item.executable_path.as_str()),
        "installSource": install_source,
        "localAudioSettingsSupported": local_settings_supported,
        "soundSettingsUri": local_settings_supported.then_some(WINDOWS_SOUND_SETTINGS_URI),
        "bluetoothSettingsUri": local_settings_supported.then_some(WINDOWS_BLUETOOTH_SETTINGS_URI),
        "optionalApp": true,
        "removable": true,
        "downloadsUrl": DOWNLOADS_URL,
        "sendAudioGuideUrl": SEND_AUDIO_GUIDE_URL,
        "microphoneGuideUrl": MICROPHONE_GUIDE_URL,
    })
}

#[cfg(all(test, feature = "backend"))]
mod tests {
    use super::*;
    use crate::locator::Installation;
    use std::cell::RefCell;

    struct FakeOps {
        platform: &'static str,
        launch_supported: bool,
        installation: Option<Installation>,
        pids: Vec<u32>,
        launched: RefCell<Vec<String>>,
        opened: RefCell<Vec<String>>,
    }

    impl FakeOps {
        fn windows(installed: bool, pids: Vec<u32>) -> Self {
            Self {
                platform: "windows",
                launch_supported: true,
                installation: installed.then(|| Installation {
                    executable_path: r"C:\Program Files\AudioRelay\AudioRelay.exe".to_string(),
                    version: "0.27.5".to_string(),
                }),
                pids,
                launched: RefCell::new(Vec::new()),
                opened: RefCell::new(Vec::new()),
            }
        }
    }

    impl platform::SystemOps for FakeOps {
        fn platform_name(&self) -> &'static str {
            self.platform
        }

        fn launch_supported(&self) -> bool {
            self.launch_supported
        }

        fn find_installation(&self) -> Option<Installation> {
            self.installation.clone()
        }

        fn running_process_ids(&self) -> Vec<u32> {
            self.pids.clone()
        }

        fn launch_executable(&self, executable_path: &str) -> anyhow::Result<()> {
            self.launched.borrow_mut().push(executable_path.to_string());
            Ok(())
        }

        fn open_url(&self, url: &str) -> anyhow::Result<()> {
            self.opened.borrow_mut().push(url.to_string());
            Ok(())
        }
    }

    #[test]
    fn health_and_snapshot_match_legacy_wire_format() {
        let ops = FakeOps::windows(true, vec![1204, 2408]);
        for cmd in ["audio-relay.health", "audio-relay.snapshot"] {
            let value = execute_with_ops(cmd, &serde_json::json!({}), &ops).unwrap();
            assert_eq!(value["platform"], "windows");
            assert_eq!(value["installed"], true);
            assert_eq!(value["running"], true);
            assert_eq!(value["processIds"], serde_json::json!([1204, 2408]));
            assert_eq!(value["version"], "0.27.5");
            assert_eq!(
                value["executablePath"],
                r"C:\Program Files\AudioRelay\AudioRelay.exe"
            );
            assert_eq!(value["downloadsUrl"], DOWNLOADS_URL);
            assert_eq!(value["sendAudioGuideUrl"], SEND_AUDIO_GUIDE_URL);
            assert_eq!(value["microphoneGuideUrl"], MICROPHONE_GUIDE_URL);
        }
    }

    #[test]
    fn launch_requires_support_and_installation() {
        let unsupported = FakeOps {
            platform: "unsupported",
            launch_supported: false,
            installation: None,
            pids: vec![],
            launched: RefCell::new(Vec::new()),
            opened: RefCell::new(Vec::new()),
        };
        let err = execute_with_ops("audio-relay.launch", &serde_json::json!({}), &unsupported)
            .unwrap_err();
        assert!(err.to_string().contains("Windows 和 macOS"));

        let missing = FakeOps::windows(false, vec![]);
        let err =
            execute_with_ops("audio-relay.launch", &serde_json::json!({}), &missing).unwrap_err();
        assert!(err.to_string().contains("未找到 AudioRelay"));
    }

    #[test]
    fn launch_runs_installed_executable_and_marks_launched() {
        let ops = FakeOps::windows(true, vec![]);
        let value = execute_with_ops("audio-relay.launch", &serde_json::json!({}), &ops).unwrap();
        assert_eq!(value["launched"], true);
        assert_eq!(
            ops.launched.borrow().as_slice(),
            &[r"C:\Program Files\AudioRelay\AudioRelay.exe".to_string()]
        );
    }

    #[test]
    fn guide_and_download_commands_open_exact_official_urls() {
        let ops = FakeOps::windows(false, vec![]);
        let cases = [
            ("audio-relay.open-downloads", DOWNLOADS_URL),
            ("audio-relay.open-send-audio-guide", SEND_AUDIO_GUIDE_URL),
            ("audio-relay.open-microphone-guide", MICROPHONE_GUIDE_URL),
        ];
        for (cmd, expected_url) in cases {
            let value = execute_with_ops(cmd, &serde_json::Value::Null, &ops).unwrap();
            assert_eq!(value["openedUrl"], expected_url);
        }
        assert_eq!(ops.opened.borrow().len(), 3);
    }

    #[test]
    fn rejects_unknown_command_and_unexpected_args() {
        let ops = FakeOps::windows(false, vec![]);
        let err =
            execute_with_ops("audio-relay.unknown", &serde_json::json!({}), &ops).unwrap_err();
        assert!(err.to_string().contains("未知命令"));

        let err = execute_with_ops(
            "audio-relay.snapshot",
            &serde_json::json!({ "extra": true }),
            &ops,
        )
        .unwrap_err();
        assert!(err.to_string().contains("不接受参数"));
    }

    #[tokio::test]
    async fn execute_rejects_invalid_command_without_touching_host() {
        let root = std::env::temp_dir().join("mpt-audio-relay-nonexistent-root");
        let err = execute(&root, "audio-relay.nope", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("未知命令"));
    }

    #[test]
    fn audio_relay_first_use_has_local_actions() {
        use crate::locator::{
            WindowsSearchRoots, classify_install_source, find_installation,
            is_safe_windows_audiorelay_exe, trusted_sibling_paths, windows_known_paths,
        };
        use std::cell::Cell;
        use std::path::{Path, PathBuf};
        use std::time::{SystemTime, UNIX_EPOCH};

        struct TempDirGuard(PathBuf);

        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        struct RefreshFakeOps {
            roots: WindowsSearchRoots,
            sibling_exe: String,
            checks: Cell<usize>,
            launched: RefCell<Vec<String>>,
        }

        impl platform::SystemOps for RefreshFakeOps {
            fn platform_name(&self) -> &'static str {
                "windows"
            }

            fn launch_supported(&self) -> bool {
                true
            }

            fn find_installation(&self) -> Option<Installation> {
                let step = self.checks.get();
                self.checks.set(step + 1);
                if step == 0 {
                    None
                } else {
                    Some(Installation {
                        executable_path: self.sibling_exe.clone(),
                        version: "0.27.5".to_string(),
                    })
                }
            }

            fn classify_install_source(&self, executable_path: &str) -> Option<&'static str> {
                Some(classify_install_source(executable_path, &self.roots))
            }

            fn running_process_ids(&self) -> Vec<u32> {
                Vec::new()
            }

            fn launch_executable(&self, executable_path: &str) -> anyhow::Result<()> {
                self.launched.borrow_mut().push(executable_path.to_string());
                Ok(())
            }

            fn open_url(&self, _url: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }

        // First-use Windows path provides real local OS settings fallbacks without fake launch.
        let windows_first_use = FakeOps::windows(false, vec![]);
        let snap = execute_with_ops(
            "audio-relay.snapshot",
            &serde_json::json!({}),
            &windows_first_use,
        )
        .unwrap();
        assert_eq!(snap["installed"], false);
        assert_eq!(snap["localAudioSettingsSupported"], true);
        assert_eq!(snap["soundSettingsUri"], WINDOWS_SOUND_SETTINGS_URI);
        assert_eq!(snap["bluetoothSettingsUri"], WINDOWS_BLUETOOTH_SETTINGS_URI);
        assert_eq!(snap["optionalApp"], true);
        assert_eq!(snap["removable"], true);

        let sound = execute_with_ops(
            "audio-relay.open-sound-settings",
            &serde_json::json!({}),
            &windows_first_use,
        )
        .unwrap();
        assert_eq!(sound["openedUrl"], WINDOWS_SOUND_SETTINGS_URI);
        assert_eq!(sound["openedLocalUtility"], true);

        let bluetooth = execute_with_ops(
            "audio-relay.open-bluetooth-settings",
            &serde_json::json!({}),
            &windows_first_use,
        )
        .unwrap();
        assert_eq!(bluetooth["openedUrl"], WINDOWS_BLUETOOTH_SETTINGS_URI);
        assert_eq!(bluetooth["openedLocalUtility"], true);
        assert_eq!(
            windows_first_use.opened.borrow().as_slice(),
            &[
                WINDOWS_SOUND_SETTINGS_URI.to_string(),
                WINDOWS_BLUETOOTH_SETTINGS_URI.to_string(),
            ]
        );

        let launch_err = execute_with_ops(
            "audio-relay.launch",
            &serde_json::json!({}),
            &windows_first_use,
        )
        .unwrap_err();
        let launch_msg = launch_err.to_string();
        assert!(launch_msg.contains("声音输出"));
        assert!(launch_msg.contains("蓝牙配对"));
        assert!(!launch_msg.contains("下载"));
        assert!(windows_first_use.launched.borrow().is_empty());

        // Non-Windows platforms reject Windows Settings URIs instead of faking success.
        let macos = FakeOps {
            platform: "macos",
            launch_supported: true,
            installation: None,
            pids: vec![],
            launched: RefCell::new(Vec::new()),
            opened: RefCell::new(Vec::new()),
        };
        for cmd in [
            "audio-relay.open-sound-settings",
            "audio-relay.open-bluetooth-settings",
        ] {
            let err = execute_with_ops(cmd, &serde_json::json!({}), &macos).unwrap_err();
            assert!(err.to_string().contains("Windows"));
        }
        assert!(macos.opened.borrow().is_empty());

        // Automatic detection covers trusted sibling runtime, portable, per-user, and standard paths.
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp_root = TempDirGuard(std::env::temp_dir().join(format!(
            "mpt-audio-relay-first-use-{}-{stamp}",
            std::process::id()
        )));
        let roots = WindowsSearchRoots {
            exe_dir: Some(temp_root.0.join("host")),
            program_files: Some(temp_root.0.join("program-files")),
            program_files_x86: Some(temp_root.0.join("program-files-x86")),
            local_app_data: Some(temp_root.0.join("local-app-data")),
            app_data: Some(temp_root.0.join("app-data")),
            user_profile: Some(temp_root.0.join("user-profile")),
            scoop_dir: Some(temp_root.0.join("user-profile").join("scoop")),
        };

        let sibling_exe = trusted_sibling_paths(roots.exe_dir.as_deref().unwrap())
            .into_iter()
            .next()
            .expect("sibling runtime path should be generated");
        let candidates = windows_known_paths(&roots);
        assert_eq!(candidates.first().map(String::as_str), Some(sibling_exe.as_str()));

        let portable_exe = roots
            .user_profile
            .as_ref()
            .unwrap()
            .join("scoop")
            .join("apps")
            .join("audiorelay")
            .join("current")
            .join("AudioRelay.exe");
        let per_user_exe = roots
            .local_app_data
            .as_ref()
            .unwrap()
            .join("Programs")
            .join("AudioRelay")
            .join("AudioRelay.exe");
        let standard_exe = roots
            .program_files
            .as_ref()
            .unwrap()
            .join("AudioRelay")
            .join("AudioRelay.exe");

        let fixtures = [
            (PathBuf::from(&sibling_exe), "bundled-runtime"),
            (portable_exe, "portable"),
            (per_user_exe, "per-user"),
            (standard_exe, "standard"),
        ];

        for (exe_path, expected_source) in &fixtures {
            std::fs::create_dir_all(exe_path.parent().unwrap()).unwrap();
            std::fs::write(exe_path, b"fixture").unwrap();
            let found = find_installation(&[], &candidates, |p| Path::new(p).is_file(), |_| None)
                .expect("fixture executable should be discovered");
            assert_eq!(PathBuf::from(&found.executable_path), *exe_path);
            assert_eq!(
                classify_install_source(&found.executable_path, &roots),
                *expected_source
            );
            std::fs::remove_file(exe_path).unwrap();
        }

        // Launch re-scans fresh before running so a newly provided trusted sibling is picked up.
        let refresh_ops = RefreshFakeOps {
            roots,
            sibling_exe: sibling_exe.clone(),
            checks: Cell::new(0),
            launched: RefCell::new(Vec::new()),
        };
        let initial =
            execute_with_ops("audio-relay.snapshot", &serde_json::json!({}), &refresh_ops).unwrap();
        assert_eq!(initial["installed"], false);

        let launched =
            execute_with_ops("audio-relay.launch", &serde_json::json!({}), &refresh_ops).unwrap();
        assert_eq!(launched["launched"], true);
        assert_eq!(launched["executablePath"], sibling_exe);
        assert_eq!(launched["installSource"], "bundled-runtime");
        assert_eq!(refresh_ops.launched.borrow().as_slice(), &[sibling_exe]);
        assert!(refresh_ops.checks.get() >= 3);

        // Path validation accepts valid local .exe files (including custom DisplayIcon names like AR.exe)
        // while blocking relative paths, UNC hosts, traversal segments, non-.exe files, and ADS paths.
        assert!(is_safe_windows_audiorelay_exe(
            r"C:\MyPowerTools\Runtimes\AudioRelay\AudioRelay.exe"
        ));
        assert!(is_safe_windows_audiorelay_exe(
            r"\\?\C:\Users\demo\AppData\Local\Programs\AudioRelay\audiorelay.exe"
        ));
        assert!(is_safe_windows_audiorelay_exe(r"D:\Custom\AR.exe"));
        for rejected in [
            "",
            r"Runtimes\AudioRelay\AudioRelay.exe",
            r"\\server\share\AudioRelay.exe",
            r"\\?\UNC\server\share\AudioRelay.exe",
            r"C:\MyPowerTools\Runtimes\..\AudioRelay\AudioRelay.exe",
            r"C:\Program Files\AudioRelay\.exe",
            r"C:\Program Files\AudioRelay\AudioRelay.bat",
            r"C:\Program Files\AudioRelay\AudioRelay.exe:alt",
        ] {
            assert!(
                !is_safe_windows_audiorelay_exe(rejected),
                "expected path to be rejected: {rejected}"
            );
        }
    }
}
