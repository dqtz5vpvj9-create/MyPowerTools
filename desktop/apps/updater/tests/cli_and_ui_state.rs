use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use mpt_updater::archive::{build_file_manifest, write_directory_zip};
use mpt_updater::cli::{
    CliCommand, CliContext, classify_process_list, parse_args, run_cli, run_cli_with_controller,
};
use mpt_updater::consent::{
    CloseTarget, ProcessController, build_consent_prompt, read_reopen_plan, resolve_consent,
};
use mpt_updater::engine::{EngineConfig, OtaEngine, OtaStage, ProgressEvent, UpdateOptions};
use mpt_updater::error::{Result, UpdaterError};
use mpt_updater::hash::sha256_file;
use mpt_updater::layout::{DistributionMode, PRODUCT_NAME, WINDOWS_RUST_EXECUTABLES, WINDOWS_X64};
use mpt_updater::package_store::PackageStore;
use mpt_updater::transaction::{ExistingInstall, RecoveryReport};
use mpt_updater::windows_ui::{
    InstallerUiConfig, InstallerViewState, WizardPhase, format_progress_bytes,
};

fn write_rust_payload(dir: &Path, version: &str) {
    fs::create_dir_all(dir).unwrap();
    for exe in WINDOWS_RUST_EXECUTABLES {
        fs::write(dir.join(exe), format!("{exe}:{version}")).unwrap();
    }
}

fn write_signed_feed(payload: &Path, feed_dir: &Path, version: &str, key: &SigningKey) -> std::path::PathBuf {
    fs::create_dir_all(feed_dir).unwrap();
    let zip_path = feed_dir.join("MyPowerTools-win-x64.zip");
    let (zip_size, zip_sha) = write_directory_zip(payload, &zip_path).unwrap();
    let manifest = build_file_manifest(payload, PRODUCT_NAME, version, &[]).unwrap();
    let manifest_path = feed_dir.join("MyPowerTools-win-x64.manifest.json");
    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    let (_, manifest_sha) = sha256_file(&manifest_path).unwrap();
    let feed = serde_json::json!({
        "schemaVersion": 1,
        "kind": "mypowertools-ota-channel-feed",
        "product": PRODUCT_NAME,
        "channel": "stable",
        "version": version,
        "full": {
            "asset": "MyPowerTools-win-x64.zip",
            "sha256": zip_sha,
            "size": zip_size,
            "manifestAsset": "MyPowerTools-win-x64.manifest.json",
            "manifestSha256": manifest_sha
        },
        "deltas": [],
        "signing": { "algorithm": "ed25519", "signed": true }
    });
    let bytes = serde_json::to_vec_pretty(&feed).unwrap();
    let feed_path = feed_dir.join("channel-stable.json");
    fs::write(&feed_path, &bytes).unwrap();
    fs::write(
        feed_dir.join("channel-stable.json.sig"),
        BASE64_STANDARD.encode(key.sign(&bytes).to_bytes()),
    )
    .unwrap();
    feed_path
}

#[test]
fn parses_legacy_kebab_and_powershell_pascal_case_cli_flags() {
    let parsed = parse_args([
        "ota",
        "apply",
        "-Channel",
        "nightly",
        "-LocalFeedPath",
        "C:/feed/channel-nightly.json",
        "-Force",
        "-AllowUnsigned",
        "--yes",
        "--no-desktop-shortcut",
        "--enable-autostart",
        "--exclude-pid",
        "1234",
        "--distribution",
        "web",
    ])
    .expect("parse ok");

    assert_eq!(parsed.command, CliCommand::Apply);
    assert_eq!(parsed.channel.as_deref(), Some("nightly"));
    assert_eq!(
        parsed.feed_source.as_deref(),
        Some("C:/feed/channel-nightly.json")
    );
    assert!(parsed.force);
    assert!(parsed.allow_unsigned);
    assert!(parsed.explicit_yes);
    assert!(!parsed.create_desktop_shortcut);
    assert!(parsed.enable_autostart);
    assert_eq!(parsed.excluded_pids, vec![1234]);
    assert_eq!(parsed.distribution_mode, DistributionMode::Web);

    // Conflicting flags are rejected just like install-windows.ps1.
    assert!(parse_args(["install", "--desktop-shortcut", "--no-desktop-shortcut"]).is_err());
    assert!(parse_args(["install", "--enable-autostart", "--no-autostart"]).is_err());
    assert!(parse_args(["install", "--start-runner", "--no-start-runner"]).is_err());
}

#[test]
fn cli_enforces_consent_and_supports_install_status_check_package_and_uninstall() {
    let temp = tempfile::tempdir().expect("tempdir");
    let key = SigningKey::from_bytes(&[77u8; 32]);
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    let install_root = temp.path().join("MyPowerTools");
    let data_root = temp.path().join("Data").join("MyPowerTools");
    let store_root = temp.path().join("Store");
    let payload = temp.path().join("payload");
    write_rust_payload(&payload, "1.5.0");
    let feed = write_signed_feed(&payload, &temp.path().join("feed"), "1.5.0", &key);

    let run = |args: Vec<String>, interactive: bool, answer: &str| {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let answer_owned = answer.to_owned();
        let mut reader = || Ok(answer_owned.clone());
        let mut ctx = CliContext {
            default_install_root: install_root.clone(),
            default_data_root: data_root.clone(),
            default_store_root: store_root.clone(),
            is_interactive: interactive,
            close_targets: vec![],
            stdout: &mut stdout,
            stderr: &mut stderr,
            read_line: &mut reader,
        };
        let res = run_cli(args, &mut ctx);
        (
            res,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    };

    // Declining consent leaves install_root untouched.
    let (res, _, _) = run(
        vec![
            "apply".into(),
            "--rid".into(),
            WINDOWS_X64.into(),
            "--feed".into(),
            feed.display().to_string(),
            "--public-key-hex".into(),
            pub_hex.clone(),
        ],
        true,
        "n",
    );
    assert!(matches!(res, Err(UpdaterError::ConsentDeclined(_))));
    assert!(!install_root.exists());

    // Confirming consent succeeds and emits download-progress JSON lines to stderr.
    let (res, stdout, stderr) = run(
        vec![
            "apply".into(),
            "--rid".into(),
            WINDOWS_X64.into(),
            "--feed".into(),
            feed.display().to_string(),
            "--public-key-hex".into(),
            pub_hex,
            "--yes".into(),
        ],
        false,
        "",
    );
    assert_eq!(res.expect("apply ok"), 0);
    assert!(stdout.contains("\"toVersion\": \"1.5.0\""));
    assert!(stderr.contains("\"event\":\"download-progress\""));
    assert!(install_root.join("mpt-core.exe").is_file());

    // Package store hash, sign-local, trust (local vs strict), rollback.
    let pkg_dir = temp.path().join("pkg-sample");
    fs::create_dir_all(&pkg_dir).unwrap();
    fs::write(
        pkg_dir.join("package.json"),
        r#"{"id":"sample-tool","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(pkg_dir.join("tool.bin"), "abc").unwrap();

    let (res, _, _) = run(vec!["package".into(), "sign-local".into(), pkg_dir.display().to_string()], false, "");
    assert_eq!(res.unwrap(), 0);

    let (res, _, _) = run(vec!["package".into(), "trust".into(), pkg_dir.display().to_string()], false, "");
    assert_eq!(res.unwrap(), 0);

    let (res, _, _) = run(
        vec![
            "package".into(),
            "trust".into(),
            pkg_dir.display().to_string(),
            "--strict".into(),
        ],
        false,
        "",
    );
    assert_eq!(res.unwrap(), 1);

    let store = PackageStore::new(store_root.clone()).unwrap();
    assert!(store.install(&pkg_dir, "tester").unwrap().success);
    assert!(store.uninstall("sample-tool", &[], false, &[]).unwrap().success);
    let (res, _, _) = run(vec!["rollback".into(), "sample-tool".into()], false, "");
    assert_eq!(res.unwrap(), 0);
    assert!(store_root.join("sample-tool").is_dir());
}

#[test]
fn consent_and_close_target_classification_cover_rust_and_legacy_executables() {
    let root = Path::new(r"C:\Users\me\AppData\Local\Programs\MyPowerTools");
    let targets = classify_process_list(
        &[
            ("MyPowerTools", r"C:\Users\me\AppData\Local\Programs\MyPowerTools\MyPowerTools.exe", ""),
            ("mpt-core", r"C:\Users\me\AppData\Local\Programs\MyPowerTools\mpt-core.exe", ""),
            ("mpt-broker", r"C:\Users\me\AppData\Local\Programs\MyPowerTools\mpt-broker.exe", ""),
            ("MyPowerTools.Runner", r"C:\other\MyPowerTools.Runner.exe", ""),
            ("unrelated", r"C:\Windows\notepad.exe", ""),
        ],
        root,
    );
    let ids: Vec<&str> = targets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, vec!["shell", "core", "broker", "runner"]);

    let prompt = build_consent_prompt(true, targets, true);
    assert!(prompt.has_targets());
    assert!(prompt.footnote.contains("Debug"));
    assert!(matches!(
        resolve_consent(false, &prompt, false, || Ok("y".to_owned())),
        Err(UpdaterError::ConsentDeclined(_))
    ));
    assert!(resolve_consent(false, &prompt, true, || Ok("yes".to_owned())).is_ok());
}

#[test]
fn cpui_installer_view_state_gates_consent_downgrade_and_rollback() {
    let temp = tempfile::tempdir().expect("tempdir");
    let key = SigningKey::from_bytes(&[5u8; 32]);
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    let mut cfg = EngineConfig::new(temp.path().join("MyPowerTools"), temp.path().join("Data"));
    cfg.runtime_identifier = WINDOWS_X64.to_owned();

    let ui_cfg = InstallerUiConfig {
        engine_config: cfg.clone(),
        channel: "stable".to_owned(),
        feed_source: None,
        package_root: None,
        target_version: None,
        allow_unsigned: false,
        force: false,
        auto_update: true,
        close_targets: vec![],
    };

    let mut state = InstallerViewState::new(&ui_cfg);
    assert_eq!(state.phase, WizardPhase::Checking);
    assert!(!state.can_start_apply());

    // Real check outcome feeds UI state.
    let payload = temp.path().join("payload");
    write_rust_payload(&payload, "2.0.0");
    let feed = write_signed_feed(&payload, &temp.path().join("feed"), "2.0.0", &key);
    let engine = OtaEngine::offline(cfg.clone());
    let outcome = engine
        .check(
            &UpdateOptions {
                channel: Some("stable".to_owned()),
                feed_source: Some(feed.display().to_string()),
                public_key_hex: Some(pub_hex.clone()),
                ..UpdateOptions::default()
            },
            &mut |_| {},
        )
        .expect("check");

    state.apply_check_outcome(&outcome);
    assert_eq!(state.phase, WizardPhase::Consent);
    assert!(!state.can_start_apply());
    state.consent_granted = true;
    assert!(state.can_start_apply());

    state.apply_progress(&ProgressEvent::download("MyPowerTools-win-x64.zip", "dl", 50, Some(100)));
    assert_eq!(state.progress_fraction, Some(0.5));
    state.apply_progress(&ProgressEvent::info(OtaStage::Swap, "swapping"));
    assert_eq!(state.logs.len(), 2);

    state.apply_failure("health failed".to_owned(), true);
    assert_eq!(state.phase, WizardPhase::Failed);
    assert!(state.rolled_back);

    // Downgrade check transitions to DowngradeBlocked.
    let downgrade = engine
        .check(
            &UpdateOptions {
                channel: Some("stable".to_owned()),
                feed_source: Some(feed.display().to_string()),
                public_key_hex: Some(pub_hex),
                current_version_override: Some("9.9.9".to_owned()),
                ..UpdateOptions::default()
            },
            &mut |_| {},
        )
        .expect("downgrade check");
    let mut dg_state = InstallerViewState::new(&ui_cfg);
    dg_state.existing_install = ExistingInstall::Rust {
        version: Some("9.9.9".to_owned()),
        missing_executables: vec![],
    };
    let mut forced_installed = downgrade;
    forced_installed.report.reason = "downgrade-blocked".to_owned();
    forced_installed.report.available = false;
    dg_state.apply_check_outcome(&forced_installed);
    assert_eq!(dg_state.phase, WizardPhase::DowngradeBlocked);
    assert!(!dg_state.can_start_apply());

    // Progress resets to indeterminate after downloads move into staging/swapping.
    state.apply_progress(&ProgressEvent::download("MyPowerTools-win-x64.zip", "dl", 1024, Some(2048)));
    assert_eq!(state.progress_fraction, Some(0.5));
    assert_eq!(state.progress_detail, "50% · 1 KB / 2 KB");
    state.apply_progress(&ProgressEvent::info(OtaStage::Stage, "extracting"));
    assert_eq!(state.progress_fraction, None);
    assert!(state.progress_detail.is_empty());
    assert_eq!(format_progress_bytes(2 * 1024 * 1024, Some(4 * 1024 * 1024)), "2.0 MB / 4.0 MB");

    // Recovery report preserves target version and step_index marks Succeeded as all-done.
    state.target_version = Some("2.0.0".to_owned());
    state.apply_recovery_report(&RecoveryReport {
        restored_transactions: vec!["tx-1".to_owned()],
        cleaned_staging_dirs: vec![],
        preserved_failed_rollbacks: vec![],
    });
    assert_eq!(state.phase, WizardPhase::Succeeded);
    assert_eq!(state.phase.step_index(), 4);
    assert_eq!(state.target_version.as_deref(), Some("2.0.0"));

    // Consent invalidation drops approval and records newly detected processes.
    state.consent_granted = true;
    state.invalidate_consent(
        vec![CloseTarget {
            id: "capture".to_owned(),
            display_name: "MyPowerTools Capture (mpt-capture)".to_owned(),
        }],
        false,
        "new process".to_owned(),
    );
    assert_eq!(state.phase, WizardPhase::Consent);
    assert!(!state.can_start_apply());

    // Local package check detects downgrade and legacy migration properly.
    let mut local_state = InstallerViewState::new(&ui_cfg);
    local_state.apply_local_ready(
        ExistingInstall::Rust {
            version: Some("3.0.0".to_owned()),
            missing_executables: vec![],
        },
        "2.0.0".to_owned(),
        false,
        vec![],
        false,
    );
    assert_eq!(local_state.phase, WizardPhase::DowngradeBlocked);
    assert!(!local_state.can_start_apply());
}

struct FakeProcessController {
    scans: Mutex<Vec<Vec<CloseTarget>>>,
    stopped: Arc<Mutex<Vec<(Vec<String>, Vec<u32>)>>>,
}

impl FakeProcessController {
    fn new(scans: Vec<Vec<CloseTarget>>, stopped: Arc<Mutex<Vec<(Vec<String>, Vec<u32>)>>>) -> Self {
        Self {
            scans: Mutex::new(scans),
            stopped,
        }
    }
}

impl ProcessController for FakeProcessController {
    fn scan(&self, _install_root: &Path, _excluded_pids: &[u32]) -> Vec<CloseTarget> {
        let mut queue = self.scans.lock().expect("lock scans");
        if queue.len() > 1 {
            queue.remove(0)
        } else {
            queue.first().cloned().unwrap_or_default()
        }
    }

    fn stop(
        &self,
        _install_root: &Path,
        targets: &[CloseTarget],
        excluded_pids: &[u32],
    ) -> Result<usize> {
        let ids: Vec<String> = targets.iter().map(|t| t.id.clone()).collect();
        self.stopped
            .lock()
            .expect("lock stopped")
            .push((ids.clone(), excluded_pids.to_vec()));
        Ok(ids.len())
    }
}

#[test]
fn process_classification_handles_exe_suffix_pinned_subdirs_capture_and_skips_updater() {
    let root = Path::new(r"C:\Users\me\AppData\Local\Programs\MyPowerTools");
    let targets = classify_process_list(
        &[
            (
                "mpt-core.exe",
                r"\\?\C:\Users\me\AppData\Local\Programs\MyPowerTools\app-1.2.3\mpt-core.exe",
                "",
            ),
            (
                "mpt-capture.exe",
                r"C:\Users\me\AppData\Local\Programs\MyPowerTools\app-1.2.3\mpt-capture.exe",
                "",
            ),
            (
                "mpt-updater.exe",
                r"C:\Users\me\AppData\Local\Programs\MyPowerTools\app-1.2.3\mpt-updater.exe",
                "",
            ),
        ],
        root,
    );
    let ids: Vec<&str> = targets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, vec!["core", "capture"]);
}

#[test]
fn cli_and_engine_stop_consented_targets_and_fail_closed_on_new_unapproved_process() {
    let temp = tempfile::tempdir().expect("tempdir");
    let key = SigningKey::from_bytes(&[19u8; 32]);
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    let install_root = temp.path().join("MyPowerTools");
    let data_root = temp.path().join("Data").join("MyPowerTools");
    let store_root = temp.path().join("Store");
    let payload = temp.path().join("payload");
    write_rust_payload(&payload, "1.6.0");
    let feed = write_signed_feed(&payload, &temp.path().join("feed"), "1.6.0", &key);

    // 1) New process appearing after consent causes fail-closed rejection with no mutation.
    let stopped_fail = Arc::new(Mutex::new(Vec::new()));
    let racing_controller = FakeProcessController::new(
        vec![
            vec![CloseTarget {
                id: "core".to_owned(),
                display_name: "MyPowerTools Core (mpt-core)".to_owned(),
            }],
            vec![
                CloseTarget {
                    id: "core".to_owned(),
                    display_name: "MyPowerTools Core (mpt-core)".to_owned(),
                },
                CloseTarget {
                    id: "capture".to_owned(),
                    display_name: "MyPowerTools Capture (mpt-capture)".to_owned(),
                },
            ],
        ],
        Arc::clone(&stopped_fail),
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut reader = || Ok("y".to_owned());
    let mut ctx = CliContext {
        default_install_root: install_root.clone(),
        default_data_root: data_root.clone(),
        default_store_root: store_root.clone(),
        is_interactive: true,
        close_targets: vec![],
        stdout: &mut stdout,
        stderr: &mut stderr,
        read_line: &mut reader,
    };
    let race_res = run_cli_with_controller(
        vec![
            "apply".into(),
            "--rid".into(),
            WINDOWS_X64.into(),
            "--feed".into(),
            feed.display().to_string(),
            "--public-key-hex".into(),
            pub_hex.clone(),
            "--exclude-pid".into(),
            "4242".into(),
        ],
        &mut ctx,
        &racing_controller,
    );
    assert!(matches!(race_res, Err(UpdaterError::ConsentDeclined(_))));
    assert!(stopped_fail.lock().unwrap().is_empty());
    assert!(!install_root.exists());

    // 2) Stable target list stops consented targets with --exclude-pid and persists reopen plan.
    let stopped_ok = Arc::new(Mutex::new(Vec::new()));
    let stable_controller = FakeProcessController::new(
        vec![vec![CloseTarget {
            id: "core".to_owned(),
            display_name: "MyPowerTools Core (mpt-core)".to_owned(),
        }]],
        Arc::clone(&stopped_ok),
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut reader = || Ok("yes".to_owned());
    let mut ctx = CliContext {
        default_install_root: install_root.clone(),
        default_data_root: data_root.clone(),
        default_store_root: store_root,
        is_interactive: true,
        close_targets: vec![],
        stdout: &mut stdout,
        stderr: &mut stderr,
        read_line: &mut reader,
    };
    let code = run_cli_with_controller(
        vec![
            "apply".into(),
            "--rid".into(),
            WINDOWS_X64.into(),
            "--feed".into(),
            feed.display().to_string(),
            "--public-key-hex".into(),
            pub_hex,
            "--exclude-pid".into(),
            "4242".into(),
        ],
        &mut ctx,
        &stable_controller,
    )
    .expect("apply ok");
    assert_eq!(code, 0);
    assert_eq!(
        *stopped_ok.lock().unwrap(),
        vec![(vec!["core".to_owned()], vec![4242])]
    );
    let reopen = read_reopen_plan(&data_root.join("ota-state"))
        .expect("read reopen")
        .expect("reopen present");
    assert_eq!(reopen.targets.len(), 1);
    assert_eq!(reopen.targets[0].id, "core");
}
