//! AudioRelay tool backend and optional CPUI view for MyPowerTools.

/// Official AudioRelay downloads page URL.
pub const DOWNLOADS_URL: &str = "https://audiorelay.net/downloads";

/// Official guide URL for streaming PC audio to a phone.
pub const SEND_AUDIO_GUIDE_URL: &str =
    "https://audiorelay.net/docs/windows/stream-audio-from-your-pc-to-your-phone";

/// Official guide URL for using a phone as a PC microphone.
pub const MICROPHONE_GUIDE_URL: &str =
    "https://audiorelay.net/docs/windows/use-your-phone-as-a-mic-for-windows";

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
    "audio-relay.open-downloads",
    "audio-relay.open-send-audio-guide",
    "audio-relay.open-microphone-guide",
];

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
                .ok_or_else(|| anyhow::anyhow!("未找到 AudioRelay，请先从官网下载并安装桌面端。"))?;
            ops.launch_executable(&installation.executable_path)?;
            let mut snapshot = build_snapshot(ops);
            if let Some(map) = snapshot.as_object_mut() {
                map.insert("launched".to_string(), serde_json::Value::Bool(true));
            }
            Ok(snapshot)
        }
        "audio-relay.open-downloads" => open_allowed_url(ops, DOWNLOADS_URL),
        "audio-relay.open-send-audio-guide" => open_allowed_url(ops, SEND_AUDIO_GUIDE_URL),
        "audio-relay.open-microphone-guide" => open_allowed_url(ops, MICROPHONE_GUIDE_URL),
        _ => anyhow::bail!("未知命令 '{command}'。"),
    }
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

    serde_json::json!({
        "platform": platform_name,
        "installed": installation.is_some(),
        "running": !process_ids.is_empty(),
        "processIds": process_ids,
        "version": installation.as_ref().map(|item| item.version.as_str()),
        "executablePath": installation.as_ref().map(|item| item.executable_path.as_str()),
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
}
