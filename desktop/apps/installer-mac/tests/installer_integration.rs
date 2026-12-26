//! Deterministic integration tests covering bundle validation, OTA feed isolation,
//! `mpt-updater` CLI invocation contract, controller state machine, and CPUI offscreen frames.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpui::{Context, Offscreen, Theme};
use mpt_installer_mac::{
    ApplyResult, BUNDLE_PUBLIC_KEY_REL_PATH, CheckResult, EMBEDDED_PUBLIC_KEY_HEX,
    HELPER_BUNDLE_SPECS, InstallerApp, InstallerArgs, LaunchAgentAction, MacArch,
    PKG_INFO_CONTENT, PKG_INFO_REL_PATH, PrimaryAction, ProgressReport,
    REQUIRED_APP_DIRECTORIES, REQUIRED_APP_EXECUTABLES, REQUIRED_INSTALLER_EXECUTABLES,
    RUNNER_HOSTED_MARKER, RUNNER_LABEL, SERVICE_MANAGER_LABEL, StatusResult, UpdaterCommand,
    UpdaterConfig, UpdaterError, UpdaterRunner, build_backup_bundle_name,
    build_rollback_failed_marker, build_updater_args, find_enclosing_product_bundle,
    launch_agent_program_arguments, plan_launch_agent_action, read_plist_bool, read_plist_string,
    read_plist_url_schemes, stamp_plist_version, validate_bundle_layout, validate_feed_json,
    validate_installer_bundle_layout, validate_plist_no_legacy_entitlements, window_options,
};

struct TempFixture(PathBuf);

impl TempFixture {
    fn new(name: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mpt-installer-mac-it-{name}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp fixture dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_exec(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dir");
    }
    std::fs::write(path, body).expect("write fixture file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).expect("stat file").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod file");
    }
}

struct FakeRunner {
    check: Mutex<Result<CheckResult, UpdaterError>>,
    apply: Mutex<Result<ApplyResult, UpdaterError>>,
    progress: Vec<ProgressReport>,
}

impl UpdaterRunner for FakeRunner {
    fn check(&self, _config: &UpdaterConfig) -> Result<CheckResult, UpdaterError> {
        self.check.lock().expect("lock check").clone()
    }

    fn apply(
        &self,
        _config: &UpdaterConfig,
        on_progress: &(dyn Fn(ProgressReport) + Send + Sync),
    ) -> Result<ApplyResult, UpdaterError> {
        for report in &self.progress {
            on_progress(report.clone());
        }
        self.apply.lock().expect("lock apply").clone()
    }

    fn status(&self, _config: &UpdaterConfig) -> Result<StatusResult, UpdaterError> {
        Ok(StatusResult::default())
    }
}

#[test]
fn validates_complete_macos13_installer_and_app_bundles_and_embedded_enclosing_path() {
    let fixture = TempFixture::new("bundles");
    let app = fixture.path().join("MyPowerTools.app");
    let main_plist = stamp_plist_version(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.mypowertools.desktop</string>
  <key>CFBundleExecutable</key><string>MyPowerTools</string>
  <key>CFBundleShortVersionString</key><string>0.0.0</string>
  <key>CFBundleVersion</key><string>0.0.0</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>CFBundleURLTypes</key><array><dict>
    <key>CFBundleURLSchemes</key><array><string>mypowertools</string></array>
  </dict></array>
</dict></plist>"#,
        "0.3.27",
    )
    .expect("stamp main plist");
    write_exec(&app.join("Contents/Info.plist"), &main_plist);
    write_exec(&app.join(PKG_INFO_REL_PATH), PKG_INFO_CONTENT);
    write_exec(&app.join(BUNDLE_PUBLIC_KEY_REL_PATH), EMBEDDED_PUBLIC_KEY_HEX);
    for rel in REQUIRED_APP_EXECUTABLES {
        write_exec(&app.join(rel), "rust-bin");
    }
    for rel in REQUIRED_APP_DIRECTORIES {
        std::fs::create_dir_all(app.join(rel)).expect("mkdir payload");
    }
    write_exec(&app.join("Contents/MacOS").join(RUNNER_HOSTED_MARKER), "1");
    write_exec(
        &app.join("Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/Info.plist"),
        r#"<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.mypowertools.runner</string>
  <key>CFBundleExecutable</key><string>mpt-core</string>
  <key>CFBundleShortVersionString</key><string>0.3.27</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
</dict></plist>"#,
    );
    write_exec(
        &app.join("Contents/MacOS/Helpers/MyPowerTools Runner.app")
            .join(PKG_INFO_REL_PATH),
        PKG_INFO_CONTENT,
    );
    write_exec(
        &app.join("Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/Info.plist"),
        r#"<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.mypowertools.web</string>
  <key>CFBundleExecutable</key><string>mpt-web</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
</dict></plist>"#,
    );
    write_exec(
        &app.join("Contents/MacOS/Helpers/MyPowerTools Web.app")
            .join(PKG_INFO_REL_PATH),
        PKG_INFO_CONTENT,
    );

    let report = validate_bundle_layout(&app, Some("0.3.27"));
    assert!(report.valid, "unexpected errors: {:?}", report.errors);

    // Removing the required mpt-capture executable must fail validation.
    std::fs::remove_file(app.join("Contents/MacOS/mpt-capture")).expect("remove mpt-capture");
    let no_capture = validate_bundle_layout(&app, Some("0.3.27"));
    assert!(!no_capture.valid);
    assert!(no_capture.errors.iter().any(|e| e.contains("mpt-capture")));
    write_exec(&app.join("Contents/MacOS/mpt-capture"), "rust-bin");

    let installer = app
        .join("Contents/Resources/Installer/MyPowerTools Installer.app");
    write_exec(
        &installer.join("Contents/Info.plist"),
        r#"<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.mypowertools.installer</string>
  <key>CFBundleExecutable</key><string>mpt-installer-mac</string>
  <key>CFBundleShortVersionString</key><string>0.3.27</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
</dict></plist>"#,
    );
    write_exec(&installer.join(PKG_INFO_REL_PATH), PKG_INFO_CONTENT);
    write_exec(
        &installer.join(BUNDLE_PUBLIC_KEY_REL_PATH),
        EMBEDDED_PUBLIC_KEY_HEX,
    );
    for rel in REQUIRED_INSTALLER_EXECUTABLES {
        write_exec(&installer.join(rel), "rust-bin");
    }
    let inst_report = validate_installer_bundle_layout(&installer, Some("0.3.27"));
    assert!(
        inst_report.valid,
        "unexpected installer errors: {:?}",
        inst_report.errors
    );
    assert_eq!(
        find_enclosing_product_bundle(&installer.join("Contents/MacOS")),
        Some(app.clone())
    );
}

#[test]
fn backup_naming_rollback_marker_and_feed_isolation_contract() {
    let backup = build_backup_bundle_name("MyPowerTools", "20261226120000123", "abc");
    assert_eq!(backup, "MyPowerTools.backup.20261226120000123.abc.app");

    let marker = build_rollback_failed_marker(
        "2026-12-26T04:00:00Z",
        "health check failed",
        "permission denied",
        "/A/MyPowerTools.backup.app",
        "/A/staged/MyPowerTools.app",
        "/A/MyPowerTools.app",
    );
    assert!(marker.contains("ROLLBACK-FAILED.txt"));
    assert!(marker.contains("/A/MyPowerTools.backup.app"));

    let feed = format!(
        r#"{{
          "schemaVersion": 1,
          "kind": "mypowertools-ota-channel-feed",
          "product": "MyPowerTools",
          "channel": "stable",
          "version": "0.3.27",
          "minOsVersion": "13.0",
          "full": {{
            "asset": "{}",
            "sha256": "{}",
            "size": 4096,
            "manifestAsset": "{}",
            "manifestSha256": "{}"
          }},
          "deltas": [],
          "signing": {{ "algorithm": "ed25519", "signed": true }}
        }}"#,
        MacArch::X64.full_package_asset(),
        "a".repeat(64),
        MacArch::X64.file_manifest_asset(),
        "b".repeat(64),
    );
    assert!(validate_feed_json(feed.as_bytes(), "stable", MacArch::X64).is_ok());

    let args = InstallerArgs::parse(["--update", "--channel", "stable"]);
    let cfg = UpdaterConfig::new(
        PathBuf::from("/Users/me/Applications/MyPowerTools.app"),
        PathBuf::from("/Users/me/Library/Application Support/MyPowerTools"),
        args.resolve_channel().to_owned(),
    );
    let cli = build_updater_args(UpdaterCommand::Apply, &cfg);
    assert_eq!(cli[0], "apply");
    assert!(cli.contains(&"--yes".to_owned()));
    assert!(cli.contains(&"--rid".to_owned()));
    assert!(cli.contains(&"--json".to_owned()));
    assert!(!cli.contains(&"--feed-platform".to_owned()));
    assert!(!cli.contains(&"--progress-jsonl".to_owned()));
}

#[test]
fn packaging_macos_assets_and_scripts_match_rust_binary_contracts() {
    let pkg_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("packaging")
        .join("macos");
    let read = |rel: &str| {
        std::fs::read_to_string(pkg_dir.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    };

    // PkgInfo must be exact 8 bytes with no trailing newline.
    let pkg_info = std::fs::read(pkg_dir.join("PkgInfo")).expect("read PkgInfo");
    assert_eq!(pkg_info, PKG_INFO_CONTENT.as_bytes());

    // Hardened runtime entitlements must carry zero legacy .NET relaxations.
    let entitlements = read("MyPowerTools.entitlements");
    assert!(validate_plist_no_legacy_entitlements(&entitlements).is_empty());

    // Outer Info.plist: macOS 13+, LSUIElement, mypowertools:// URL scheme, MyPowerTools executable.
    let main_plist = read("Info.plist");
    assert_eq!(read_plist_string(&main_plist, "CFBundleIdentifier").as_deref(), Some("com.mypowertools.desktop"));
    assert_eq!(read_plist_string(&main_plist, "CFBundleExecutable").as_deref(), Some("MyPowerTools"));
    assert_eq!(read_plist_string(&main_plist, "LSMinimumSystemVersion").as_deref(), Some("13.0"));
    assert_eq!(read_plist_bool(&main_plist, "LSUIElement"), Some(true));
    assert!(read_plist_url_schemes(&main_plist).iter().any(|s| s == "mypowertools"));

    // Installer Info.plist: macOS 13+, mpt-installer-mac executable.
    let inst_plist = read("Installer.Info.plist");
    assert_eq!(read_plist_string(&inst_plist, "CFBundleIdentifier").as_deref(), Some("com.mypowertools.installer"));
    assert_eq!(read_plist_string(&inst_plist, "CFBundleExecutable").as_deref(), Some("mpt-installer-mac"));
    assert_eq!(read_plist_string(&inst_plist, "LSMinimumSystemVersion").as_deref(), Some("13.0"));

    // Helper plists match HELPER_BUNDLE_SPECS and declare no URL schemes.
    let helper_files = [
        ("Helpers/Runner.Info.plist", "MyPowerTools Runner.app"),
        ("Helpers/Web.Info.plist", "MyPowerTools Web.app"),
        ("Helpers/Shell.Info.plist", "MyPowerTools Shell.app"),
        ("Helpers/ServiceManager.Info.plist", "MyPowerTools ServiceManager.app"),
        ("Helpers/RemoteNotifications.Info.plist", "MyPowerTools Remote Notifications.app"),
    ];
    for (file, bundle_name) in helper_files {
        let spec = HELPER_BUNDLE_SPECS
            .iter()
            .find(|s| s.bundle_name == bundle_name)
            .expect("helper spec");
        let xml = read(file);
        assert_eq!(read_plist_string(&xml, "CFBundleIdentifier").as_deref(), Some(spec.bundle_identifier));
        assert_eq!(read_plist_string(&xml, "CFBundleExecutable").as_deref(), Some(spec.executable_name));
        assert_eq!(read_plist_string(&xml, "LSMinimumSystemVersion").as_deref(), Some("13.0"));
        assert!(read_plist_url_schemes(&xml).is_empty());
        if spec.requires_lsui_element {
            assert_eq!(read_plist_bool(&xml, "LSUIElement"), Some(true));
        }
        if spec.requires_background_only {
            assert_eq!(read_plist_bool(&xml, "LSBackgroundOnly"), Some(true));
        }
    }

    // Scripts must ship mpt-capture, colocated binaries, opt-in LaunchAgent, and exact mpt-core args.
    let build_sh = read("build-bundle.sh");
    assert!(build_sh.contains("mpt-capture"));
    assert!(build_sh.contains("$MAC_ROOT/mpt-core"));
    assert!(build_sh.contains("$MAC_ROOT/mpt-web"));
    assert!(build_sh.contains("$MAC_ROOT/mpt-updater"));
    assert!(build_sh.contains("$MAC_ROOT/mpt-capture"));

    let validate_sh = read("validate-bundle.sh");
    assert!(validate_sh.contains("Contents/MacOS/mpt-capture"));
    assert!(validate_sh.contains("Contents/PkgInfo"));
    assert!(validate_sh.contains("macos13"));

    let agent_sh = read("manage-launch-agent.sh");
    assert!(agent_sh.contains("$APP_TRIM/Contents/MacOS/mpt-core"));
    assert!(agent_sh.contains("--data-root"));
    assert!(!agent_sh.contains("args = [exe, \"--modules\""));
    assert!(!agent_sh.contains("args = [exe, \"--deploy-root\""));

    let install_sh = read("install-macos.sh");
    assert!(install_sh.contains("--enable-launch-agent"));
    assert!(install_sh.contains("--disable-launch-agent"));
    assert!(install_sh.contains("opt-in-preserve-existing"));
    assert!(install_sh.contains("ROLLBACK-FAILED.txt"));
    assert!(!install_sh.contains("\"--modules\""));
    assert!(!install_sh.contains("\"--deploy-root\""));

    let release_sh = read("release-ota.sh");
    assert!(release_sh.contains("macos13-$ARCH"));
    assert!(release_sh.contains("*-osx-arm64.json"));
    assert!(release_sh.contains("*-osx-x64.json"));
    assert!(release_sh.contains("feed-create"));

    let smoke_sh = read("smoke-test.sh");
    assert!(smoke_sh.contains("manage-launch-agent.sh"));
    assert!(smoke_sh.contains("--no-load"));
    assert!(smoke_sh.contains("--skip-archive"));

    // LaunchAgent contract helpers stay consistent with scripts.
    assert_eq!(
        launch_agent_program_arguments(
            RUNNER_LABEL,
            "/Users/me/Applications/MyPowerTools.app",
            "/Users/me/Library/Application Support/MyPowerTools",
        )
        .unwrap(),
        vec![
            "/Users/me/Applications/MyPowerTools.app/Contents/MacOS/mpt-core",
            "--data-root",
            "/Users/me/Library/Application Support/MyPowerTools",
        ]
    );
    assert!(
        launch_agent_program_arguments(
            SERVICE_MANAGER_LABEL,
            "/Users/me/Applications/MyPowerTools.app",
            "/Users/me/Library/Application Support/MyPowerTools",
        )
        .is_err()
    );
    assert_eq!(
        plan_launch_agent_action(false, false, false, false).unwrap(),
        LaunchAgentAction::KeepDisabled
    );
}

#[test]
fn cpui_offscreen_renders_static_idle_window_with_no_repaint_loop() {
    let opts = window_options();
    assert_eq!(opts.size, (460.0, 320.0));
    assert!(!opts.resizable);
    assert_eq!(opts.themes.0.motion, 0.0);
    assert_eq!(opts.themes.1.motion, 0.0);

    let runner = Arc::new(FakeRunner {
        check: Mutex::new(Ok(CheckResult {
            installed: true,
            available: true,
            current_version: Some("0.3.26".to_owned()),
            latest_version: Some("0.3.27".to_owned()),
            reason: Some("update-available".to_owned()),
            ..CheckResult::default()
        })),
        apply: Mutex::new(Ok(ApplyResult {
            success: true,
            to_version: Some("0.3.27".to_owned()),
            ..ApplyResult::default()
        })),
        progress: vec![],
    });
    let cfg = UpdaterConfig::new(
        PathBuf::from("/Users/me/Applications/MyPowerTools.app"),
        PathBuf::from("/Users/me/Library/Application Support/MyPowerTools"),
        "stable".to_owned(),
    );
    let mut app = InstallerApp::with_runner(cfg, false, false, runner);
    assert_eq!(app.controller().state.action, PrimaryAction::None);

    let mut target = Offscreen::new(460.0, 320.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(Theme {
        motion: 0.0,
        ..Theme::light()
    });
    let output = ctx.frame(&mut target, &mut app);
    assert!(output.drawn);
    assert!(!output.repaint, "idle installer window must not repaint continuously");
    let second = ctx.frame(&mut target, &mut app);
    assert_eq!(second.damaged, 0.0);
    assert!(!second.repaint);

    // Ensure background check runs and settles cleanly when simulated on macOS.
    let runner_mac = Arc::new(FakeRunner {
        check: Mutex::new(Ok(CheckResult {
            installed: true,
            available: false,
            current_version: Some("0.3.27".to_owned()),
            latest_version: Some("0.3.27".to_owned()),
            reason: Some("up-to-date".to_owned()),
            ..CheckResult::default()
        })),
        apply: Mutex::new(Ok(ApplyResult::default())),
        progress: vec![],
    });
    let cfg_mac = UpdaterConfig::new(
        PathBuf::from("/Users/me/Applications/MyPowerTools.app"),
        PathBuf::from("/Users/me/Library/Application Support/MyPowerTools"),
        "stable".to_owned(),
    );
    let mut mac_app = InstallerApp::with_runner(cfg_mac, false, true, runner_mac);
    let _ = ctx.frame(&mut target, &mut mac_app);
    let deadline = Instant::now() + Duration::from_secs(2);
    while mac_app.controller().state.busy && Instant::now() < deadline {
        let _ = ctx.frame(&mut target, &mut mac_app);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!mac_app.controller().state.busy);
    assert_eq!(mac_app.controller().state.action, PrimaryAction::Open);
    let settled = ctx.frame(&mut target, &mut mac_app);
    assert!(!settled.repaint);
}
