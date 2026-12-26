use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use mpt_updater::archive::{
    ExtractionLimits, build_file_manifest, create_delta_zip, extract_zip_safely,
    inspect_zip_entry_attributes, write_directory_zip,
};
use mpt_updater::engine::{
    EngineConfig, LocalInstallOptions, OtaEngine, UninstallOptions, UpdateOptions,
    build_health_report,
};
use mpt_updater::error::UpdaterError;
use mpt_updater::feed::{FILE_MANIFEST_KIND, FileManifest, FileManifestEntry};
use mpt_updater::hash::sha256_file;
use mpt_updater::layout::{
    ACTIVE_VERSION_POINTER_FILE, DistributionMode, PRODUCT_NAME, WINDOWS_OPTIONAL_RUST_EXECUTABLES,
    WINDOWS_RUST_EXECUTABLES, WINDOWS_X64,
};
use mpt_updater::transaction::{
    DEV_OVERLAY_MARKER, DeltaBackupRecord, ExistingInstall, ROLLBACK_FAILED_MARKER,
    TransactionJournal, UpdateLock, apply_delta_update, apply_full_install, clear_stale_ota_state,
    detect_existing_install, recover_pending_transactions,
};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

fn write_rust_payload(dir: &Path, version_tag: &str) {
    fs::create_dir_all(dir).expect("mkdir payload");
    for exe in WINDOWS_RUST_EXECUTABLES {
        fs::write(dir.join(exe), format!("{exe}:{version_tag}")).expect("write exe");
    }
    fs::write(dir.join("notes.txt"), format!("release {version_tag}")).expect("write notes");
}

fn build_signed_release_feed(
    payload_dir: &Path,
    feed_dir: &Path,
    version: &str,
    signing_key: &SigningKey,
    deltas: serde_json::Value,
) -> std::path::PathBuf {
    fs::create_dir_all(feed_dir).expect("mkdir feed");
    let zip_path = feed_dir.join("MyPowerTools-win-x64.zip");
    let (zip_size, zip_sha) = write_directory_zip(payload_dir, &zip_path).expect("zip");

    let manifest = build_file_manifest(payload_dir, PRODUCT_NAME, version, &[]).expect("manifest");
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).expect("manifest json");
    let manifest_path = feed_dir.join("MyPowerTools-win-x64.manifest.json");
    fs::write(&manifest_path, &manifest_bytes).expect("write manifest");
    let (_, manifest_sha) = sha256_file(&manifest_path).expect("hash manifest");

    let feed_json = serde_json::json!({
        "schemaVersion": 1,
        "kind": "mypowertools-ota-channel-feed",
        "product": PRODUCT_NAME,
        "channel": "stable",
        "version": version,
        "publishedAtUtc": "2026-01-01T00:00:00Z",
        "full": {
            "asset": "MyPowerTools-win-x64.zip",
            "sha256": zip_sha,
            "size": zip_size,
            "manifestAsset": "MyPowerTools-win-x64.manifest.json",
            "manifestSha256": manifest_sha
        },
        "deltas": deltas,
        "signing": {
            "algorithm": "ed25519",
            "signed": true,
            "publicKeyHex": "",
            "signatureAsset": "channel-stable.json.sig"
        }
    });
    let feed_bytes = serde_json::to_vec_pretty(&feed_json).expect("feed json");
    let feed_path = feed_dir.join("channel-stable.json");
    fs::write(&feed_path, &feed_bytes).expect("write feed");
    let sig_b64 = BASE64_STANDARD.encode(signing_key.sign(&feed_bytes).to_bytes());
    fs::write(feed_dir.join("channel-stable.json.sig"), sig_b64).expect("write sig");
    feed_path
}

fn make_win_config(root: &Path) -> EngineConfig {
    let mut cfg = EngineConfig::new(
        root.join("MyPowerTools"),
        root.join("Data").join("MyPowerTools"),
    );
    cfg.runtime_identifier = WINDOWS_X64.to_owned();
    cfg.distribution_mode = DistributionMode::Full;
    cfg.protected_roots = vec![root.to_path_buf()];
    cfg
}

#[test]
fn full_install_upgrade_retains_data_blocks_downgrade_and_cleans_dev_marker() {
    let temp = tempfile::tempdir().expect("tempdir");
    let key = SigningKey::from_bytes(&[9u8; 32]);
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    let cfg = make_win_config(temp.path());
    let engine = OtaEngine::offline(cfg.clone());

    let user_settings = cfg.data_root.join("settings.json");
    fs::create_dir_all(&cfg.data_root).expect("mkdir data");
    fs::write(&user_settings, r#"{"theme":"dark"}"#).expect("write settings");

    // 1) Fresh install 1.0.0 via signed feed.
    let v1_payload = temp.path().join("payload-v1");
    write_rust_payload(&v1_payload, "1.0.0");
    fs::write(v1_payload.join("dev-update.manifest.json"), "{}").expect("dev marker");
    let v1_feed = build_signed_release_feed(
        &v1_payload,
        &temp.path().join("feed-v1"),
        "1.0.0",
        &key,
        serde_json::json!([]),
    );
    let opts_v1 = UpdateOptions {
        channel: Some("stable".to_owned()),
        feed_source: Some(v1_feed.display().to_string()),
        public_key_hex: Some(pub_hex.clone()),
        explicit_yes: true,
        ..UpdateOptions::default()
    };
    let report1 = engine
        .apply(&opts_v1, vec![], || Ok("n".to_owned()), &mut |_| {})
        .expect("fresh install succeeds");
    assert!(report1.success);
    assert_eq!(report1.to_version.as_deref(), Some("1.0.0"));
    assert_eq!(report1.fresh_install, Some(true));
    assert!(!cfg.install_root.join("dev-update.manifest.json").exists());
    assert_eq!(
        fs::read_to_string(&user_settings).unwrap(),
        r#"{"theme":"dark"}"#
    );

    // 2) Upgrade to 1.2.0 retains user data.
    let v2_payload = temp.path().join("payload-v2");
    write_rust_payload(&v2_payload, "1.2.0");
    let v2_feed = build_signed_release_feed(
        &v2_payload,
        &temp.path().join("feed-v2"),
        "1.2.0",
        &key,
        serde_json::json!([]),
    );
    let opts_v2 = UpdateOptions {
        channel: Some("stable".to_owned()),
        feed_source: Some(v2_feed.display().to_string()),
        explicit_yes: true,
        ..UpdateOptions::default()
    };
    let report2 = engine
        .apply(&opts_v2, vec![], || Ok("n".to_owned()), &mut |_| {})
        .expect("upgrade succeeds");
    assert!(report2.success);
    assert_eq!(report2.from_version, "1.0.0");
    assert_eq!(report2.to_version.as_deref(), Some("1.2.0"));
    assert_eq!(
        fs::read_to_string(cfg.install_root.join("MyPowerTools.exe")).unwrap(),
        "MyPowerTools.exe:1.2.0"
    );
    assert_eq!(
        fs::read_to_string(&user_settings).unwrap(),
        r#"{"theme":"dark"}"#
    );

    // 3) Downgrade back to 1.0.0 is blocked without --force.
    assert!(matches!(
        engine.apply(&opts_v1, vec![], || Ok("y".to_owned()), &mut |_| {}),
        Err(UpdaterError::DowngradeBlocked { .. })
    ));
    assert_eq!(
        fs::read_to_string(cfg.install_root.join("MyPowerTools.exe")).unwrap(),
        "MyPowerTools.exe:1.2.0"
    );
}

#[test]
fn detects_and_migrates_legacy_dotnet_install_with_backup_and_data_retention() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg = make_win_config(temp.path());

    // Simulate an old .NET installation layout.
    let shell_dir = cfg.install_root.join("Shell");
    let runtime_dir = cfg.install_root.join("Runtime").join("dotnet");
    fs::create_dir_all(&shell_dir).expect("mkdir shell");
    fs::create_dir_all(&runtime_dir).expect("mkdir dotnet");
    fs::write(
        shell_dir.join("MyPowerTools.Shell.Avalonia.exe"),
        "old-shell",
    )
    .expect("write");
    fs::write(
        cfg.install_root.join("install.manifest.json"),
        r#"{"version":"0.8.0"}"#,
    )
    .expect("write manifest");

    fs::create_dir_all(&cfg.data_root).expect("mkdir data");
    fs::write(cfg.data_root.join("user.db"), "important-user-data").expect("write db");

    let detected =
        detect_existing_install(&cfg.install_root, &cfg.state_root, WINDOWS_RUST_EXECUTABLES);
    assert!(matches!(detected, ExistingInstall::LegacyDotNet { .. }));
    assert_eq!(detected.version(), Some("0.8.0"));

    let pkg = temp.path().join("rust-pkg");
    write_rust_payload(&pkg, "1.0.0");

    let engine = OtaEngine::offline(cfg.clone());
    let report = engine
        .install_local_package(
            &LocalInstallOptions {
                package_root: pkg,
                version: "1.0.0".to_owned(),
                channel: "stable".to_owned(),
                force: false,
                dry_run: false,
                keep_backup: false,
                create_desktop_shortcut: false,
                create_start_menu_shortcut: true,
                enable_autostart: false,
                explicit_yes: true,
                is_interactive: false,
            },
            || Ok("n".to_owned()),
            &mut |_| {},
        )
        .expect("legacy migration succeeds");

    assert!(report.legacy_migrated);
    assert!(report.data_retained);
    let backup = Path::new(
        report
            .legacy_backup_dir
            .as_deref()
            .expect("legacy backup preserved"),
    );
    assert!(
        backup
            .join("Shell")
            .join("MyPowerTools.Shell.Avalonia.exe")
            .is_file()
    );
    assert!(cfg.install_root.join("mpt-updater.exe").is_file());
    assert!(!cfg.install_root.join("Runtime").exists());
    assert_eq!(
        fs::read_to_string(cfg.data_root.join("user.db")).unwrap(),
        "important-user-data"
    );
}

#[test]
fn failed_health_check_rolls_back_to_exact_previous_install() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg = make_win_config(temp.path());
    write_rust_payload(&cfg.install_root, "1.0.0");

    let bad_pkg = temp.path().join("bad-v2");
    fs::create_dir_all(&bad_pkg).expect("mkdir");
    fs::write(bad_pkg.join("MyPowerTools.exe"), "broken-2.0").expect("write");

    let res = apply_full_install(
        &bad_pkg,
        &cfg.install_root,
        &cfg.data_root,
        &cfg.state_root,
        "2.0.0",
        false,
        false,
        |root| build_health_report(root, "2.0.0", WINDOWS_RUST_EXECUTABLES, None),
    );
    assert!(matches!(res, Err(UpdaterError::RolledBack(_))));
    assert_eq!(
        fs::read_to_string(cfg.install_root.join("MyPowerTools.exe")).unwrap(),
        "MyPowerTools.exe:1.0.0"
    );
    assert!(cfg.install_root.join("mpt-core.exe").is_file());
}

#[test]
fn recovers_interrupted_transaction_and_preserves_failed_rollback_marker() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg = make_win_config(temp.path());
    let backup = temp.path().join("MyPowerTools.__backup__.tx1");
    let staging = temp.path().join("MyPowerTools.__staging__.tx1");
    write_rust_payload(&backup, "1.0.0");
    write_rust_payload(&staging, "1.1.0");

    let tx_dir = cfg.state_root.join("transactions").join("tx1");
    fs::create_dir_all(&tx_dir).expect("mkdir tx");
    let journal = TransactionJournal {
        transaction_id: "tx1".to_owned(),
        kind: "full".to_owned(),
        phase: "swapping".to_owned(),
        target_version: "1.1.0".to_owned(),
        install_root: cfg.install_root.display().to_string(),
        staging_dir: Some(staging.display().to_string()),
        backup_dir: Some(backup.display().to_string()),
        had_previous: true,
        is_legacy_migration: false,
        started_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        completed_at_utc: None,
        delta_backups: Vec::new(),
    };
    fs::write(
        tx_dir.join("journal.json"),
        serde_json::to_vec_pretty(&journal).unwrap(),
    )
    .expect("write journal");

    let failed_tx = cfg.state_root.join("transactions").join("tx-failed");
    fs::create_dir_all(&failed_tx).expect("mkdir failed");
    fs::write(failed_tx.join(ROLLBACK_FAILED_MARKER), "keep me").expect("write marker");

    let recovery =
        recover_pending_transactions(&cfg.state_root, &cfg.install_root).expect("recover");
    assert_eq!(recovery.restored_transactions, vec!["tx1".to_owned()]);
    assert_eq!(recovery.preserved_failed_rollbacks.len(), 1);
    assert!(cfg.install_root.join("MyPowerTools.exe").is_file());
    assert!(!staging.exists());

    // Stale sweep must NEVER delete a transaction containing ROLLBACK-FAILED.txt.
    clear_stale_ota_state(&cfg.state_root, &["1.0.0"], u64::MAX, 0).expect("sweep");
    assert!(failed_tx.join(ROLLBACK_FAILED_MARKER).is_file());
}

#[test]
fn delta_apply_detects_drift_blocks_protected_delete_and_recovers_with_full_package() {
    let temp = tempfile::tempdir().expect("tempdir");
    let key = SigningKey::from_bytes(&[33u8; 32]);
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    let cfg = make_win_config(temp.path());

    // Prepare v1 installed layout.
    let v1_dir = temp.path().join("v1");
    write_rust_payload(&v1_dir, "1.0.0");
    fs::write(v1_dir.join("obsolete.txt"), "remove-me").expect("write");
    fs::write(
        v1_dir.join("install.manifest.json"),
        r#"{"version":"1.0.0"}"#,
    )
    .expect("write");
    write_rust_payload(&cfg.install_root, "1.0.0");
    fs::write(cfg.install_root.join("obsolete.txt"), "remove-me").expect("write");
    fs::write(
        cfg.install_root.join("install.manifest.json"),
        r#"{"version":"1.0.0"}"#,
    )
    .expect("write");

    let v1_manifest = build_file_manifest(&v1_dir, PRODUCT_NAME, "1.0.0", &[]).unwrap();
    fs::create_dir_all(&cfg.state_root).expect("mkdir state");
    let target_manifest_path = cfg.state_root.join("installed-files.manifest.json");
    fs::write(
        &target_manifest_path,
        serde_json::to_vec_pretty(&v1_manifest).unwrap(),
    )
    .unwrap();
    let (_, v1_manifest_sha) = sha256_file(&target_manifest_path).unwrap();

    // Prepare v2 payload with updated file + obsolete deleted.
    let v2_dir = temp.path().join("v2");
    write_rust_payload(&v2_dir, "2.0.0");
    let v2_manifest = build_file_manifest(&v2_dir, PRODUCT_NAME, "2.0.0", &[]).unwrap();
    let feed_dir = temp.path().join("feed");
    fs::create_dir_all(&feed_dir).expect("mkdir feed");
    let delta_zip = feed_dir.join("MyPowerTools-1.0.0-to-2.0.0.ota.zip");
    let (delta_sha, plan) = create_delta_zip(
        &v2_dir,
        &v2_manifest,
        &v1_manifest,
        &delta_zip,
        &["install.manifest.json"],
        true,
    )
    .expect("delta zip");
    assert_eq!(plan.delete_count, 1); // obsolete.txt only; install.manifest.json protected!
    assert_eq!(plan.delete[0].path, "obsolete.txt");

    // Mutate target to trigger drift rejection without altering install_root further.
    fs::write(cfg.install_root.join("notes.txt"), "drifted!").unwrap();
    let drift_err = apply_delta_update(
        &delta_zip,
        &delta_sha,
        &cfg.install_root,
        &cfg.data_root,
        &target_manifest_path,
        &cfg.state_root,
        true,
        false,
        false,
        &["install.manifest.json"],
        |root| build_health_report(root, "2.0.0", WINDOWS_RUST_EXECUTABLES, None),
    );
    assert!(matches!(
        drift_err,
        Err(UpdaterError::IntegrityMismatch { .. })
    ));

    // Engine apply sees delta failure (due to drift) and falls back to full recovery automatically!
    let delta_size = fs::metadata(&delta_zip).unwrap().len();
    let feed_path = build_signed_release_feed(
        &v2_dir,
        &feed_dir,
        "2.0.0",
        &key,
        serde_json::json!([{
            "fromVersion": "1.0.0",
            "fromManifestSha256": v1_manifest_sha,
            "asset": "MyPowerTools-1.0.0-to-2.0.0.ota.zip",
            "sha256": delta_sha,
            "size": delta_size,
            "sourceManifestSha256": plan.source_manifest_sha256
        }]),
    );
    let engine = OtaEngine::offline(cfg.clone());
    let report = engine
        .apply(
            &UpdateOptions {
                channel: Some("stable".to_owned()),
                feed_source: Some(feed_path.display().to_string()),
                public_key_hex: Some(pub_hex),
                explicit_yes: true,
                apply_deletes: true,
                ..UpdateOptions::default()
            },
            vec![],
            || Ok("n".to_owned()),
            &mut |_| {},
        )
        .expect("full recovery succeeds");
    assert_eq!(report.package_kind.as_deref(), Some("full-recovery"));
    assert_eq!(
        fs::read_to_string(cfg.install_root.join("MyPowerTools.exe")).unwrap(),
        "MyPowerTools.exe:2.0.0"
    );
}

/// Patches `version_made_by` OS byte and `external_file_attributes` directly inside
/// a ZIP archive's Central Directory header so cross-platform symlink/reparse fixtures
/// carry exact on-disk attributes on Windows, macOS, and Linux (CRC-32 covers payload only).
fn patch_zip_cd_entry_attrs(
    zip_path: &Path,
    target_index: usize,
    os_byte: u8,
    external_attrs: u32,
) {
    let mut bytes = fs::read(zip_path).expect("read zip fixture");
    let eocd_pos = (0..=bytes.len() - 22)
        .rev()
        .find(|&i| {
            &bytes[i..i + 4] == b"PK\x05\x06"
                && i + 22 + u16::from_le_bytes([bytes[i + 20], bytes[i + 21]]) as usize
                    == bytes.len()
        })
        .expect("eocd found");
    let cd_offset =
        u32::from_le_bytes(bytes[eocd_pos + 16..eocd_pos + 20].try_into().unwrap()) as usize;
    let total =
        u16::from_le_bytes(bytes[eocd_pos + 10..eocd_pos + 12].try_into().unwrap()) as usize;
    assert!(target_index < total, "target entry index out of range");

    let mut pos = cd_offset;
    for idx in 0..=target_index {
        assert_eq!(&bytes[pos..pos + 4], b"PK\x01\x02", "valid cdfh signature");
        if idx == target_index {
            bytes[pos + 5] = os_byte;
            bytes[pos + 38..pos + 42].copy_from_slice(&external_attrs.to_le_bytes());
            break;
        }
        let name_len = u16::from_le_bytes(bytes[pos + 28..pos + 30].try_into().unwrap()) as usize;
        let extra_len = u16::from_le_bytes(bytes[pos + 30..pos + 32].try_into().unwrap()) as usize;
        let comment_len =
            u16::from_le_bytes(bytes[pos + 32..pos + 34].try_into().unwrap()) as usize;
        pos += 46 + name_len + extra_len + comment_len;
    }

    let mut file = File::create(zip_path).expect("rewrite zip fixture");
    file.seek(SeekFrom::Start(0)).expect("seek");
    file.write_all(&bytes).expect("write patched zip");
    file.sync_all().expect("sync patched zip");
}

#[test]
fn zip_extractor_blocks_slip_symlinks_duplicates_and_size_bombs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dest = temp.path().join("out");

    // Zip slip.
    let slip_zip = temp.path().join("slip.zip");
    {
        let mut w = ZipWriter::new(File::create(&slip_zip).unwrap());
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        w.start_file("../escape.txt", opts).unwrap();
        w.write_all(b"evil").unwrap();
        w.finish().unwrap();
    }
    assert!(matches!(
        extract_zip_safely(&slip_zip, &dest, ExtractionLimits::default()),
        Err(UpdaterError::UnsafePath(_))
    ));

    // Symlink entry: preserve Unix symlink mode bits in the actual Central Directory header
    // and assert the fixture properties before extraction.
    let sym_zip = temp.path().join("sym.zip");
    {
        let mut w = ZipWriter::new(File::create(&sym_zip).unwrap());
        let opts = SimpleFileOptions::default().unix_permissions(0o120777);
        w.start_file("link", opts).unwrap();
        w.write_all(b"/etc/passwd").unwrap();
        w.finish().unwrap();
    }
    patch_zip_cd_entry_attrs(&sym_zip, 0, 3, 0o120777u32 << 16);
    let sym_attrs = inspect_zip_entry_attributes(&sym_zip, 10).expect("inspect sym zip");
    assert_eq!(sym_attrs.len(), 1);
    assert_eq!(sym_attrs[0].version_made_by_os, 3);
    assert_eq!(sym_attrs[0].raw_unix_mode(), 0o120777);
    assert!(sym_attrs[0].is_symlink_or_reparse());
    assert!(matches!(
        extract_zip_safely(&sym_zip, &dest, ExtractionLimits::default()),
        Err(UpdaterError::UnsafePath(_))
    ));

    // Symlink mode bits carried under a DOS creator OS byte (common on Windows-crafted zips).
    let sym_dos_zip = temp.path().join("sym-dos.zip");
    {
        let mut w = ZipWriter::new(File::create(&sym_dos_zip).unwrap());
        let opts = SimpleFileOptions::default();
        w.start_file("link-dos", opts).unwrap();
        w.write_all(b"/etc/passwd").unwrap();
        w.finish().unwrap();
    }
    patch_zip_cd_entry_attrs(&sym_dos_zip, 0, 0, 0o120777u32 << 16);
    let sym_dos_attrs = inspect_zip_entry_attributes(&sym_dos_zip, 10).expect("inspect sym-dos");
    assert_eq!(sym_dos_attrs[0].version_made_by_os, 0);
    assert!(sym_dos_attrs[0].is_symlink_or_reparse());
    assert!(matches!(
        extract_zip_safely(&sym_dos_zip, &dest, ExtractionLimits::default()),
        Err(UpdaterError::UnsafePath(_))
    ));

    // Windows NTFS reparse-point attribute (FILE_ATTRIBUTE_REPARSE_POINT = 0x0400).
    let reparse_zip = temp.path().join("reparse.zip");
    {
        let mut w = ZipWriter::new(File::create(&reparse_zip).unwrap());
        let opts = SimpleFileOptions::default();
        w.start_file("junction", opts).unwrap();
        w.write_all(b"target").unwrap();
        w.finish().unwrap();
    }
    patch_zip_cd_entry_attrs(&reparse_zip, 0, 10, 0x0410);
    let reparse_attrs = inspect_zip_entry_attributes(&reparse_zip, 10).expect("inspect reparse");
    assert_eq!(reparse_attrs[0].dos_attributes(), 0x0410);
    assert!(reparse_attrs[0].is_symlink_or_reparse());
    assert!(matches!(
        extract_zip_safely(&reparse_zip, &dest, ExtractionLimits::default()),
        Err(UpdaterError::UnsafePath(_))
    ));

    // Special Unix file (FIFO).
    let fifo_zip = temp.path().join("fifo.zip");
    {
        let mut w = ZipWriter::new(File::create(&fifo_zip).unwrap());
        let opts = SimpleFileOptions::default();
        w.start_file("pipe", opts).unwrap();
        w.write_all(b"").unwrap();
        w.finish().unwrap();
    }
    patch_zip_cd_entry_attrs(&fifo_zip, 0, 3, 0o010644u32 << 16);
    assert!(matches!(
        extract_zip_safely(&fifo_zip, &dest, ExtractionLimits::default()),
        Err(UpdaterError::UnsafePath(_))
    ));

    // Case-insensitive duplicate collision.
    let dup_zip = temp.path().join("dup.zip");
    {
        let mut w = ZipWriter::new(File::create(&dup_zip).unwrap());
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        w.start_file("Readme.txt", opts).unwrap();
        w.write_all(b"one").unwrap();
        w.start_file("readme.txt", opts).unwrap();
        w.write_all(b"two").unwrap();
        w.finish().unwrap();
    }
    assert!(matches!(
        extract_zip_safely(&dup_zip, &dest, ExtractionLimits::default()),
        Err(UpdaterError::Archive(_))
    ));
    assert!(!dest.join("Readme.txt").exists());

    // File/directory ancestor collision.
    let collide_zip = temp.path().join("collide.zip");
    {
        let mut w = ZipWriter::new(File::create(&collide_zip).unwrap());
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        w.start_file("foo", opts).unwrap();
        w.write_all(b"file").unwrap();
        w.start_file("foo/bar.txt", opts).unwrap();
        w.write_all(b"nested").unwrap();
        w.finish().unwrap();
    }
    assert!(matches!(
        extract_zip_safely(&collide_zip, &dest, ExtractionLimits::default()),
        Err(UpdaterError::Archive(_))
    ));

    // Size limit enforcement.
    let bomb_zip = temp.path().join("bomb.zip");
    {
        let mut w = ZipWriter::new(File::create(&bomb_zip).unwrap());
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        w.start_file("big.bin", opts).unwrap();
        w.write_all(&vec![b'A'; 4096]).unwrap();
        w.finish().unwrap();
    }
    assert!(matches!(
        extract_zip_safely(
            &bomb_zip,
            &dest,
            ExtractionLimits {
                max_entries: 10,
                max_file_bytes: 1024,
                max_total_bytes: 4096,
            }
        ),
        Err(UpdaterError::Archive(_))
    ));
    assert!(!dest.join("big.bin").exists());
}

#[test]
fn recovers_interrupted_delta_and_verifying_full_transactions_and_ignores_foreign_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg = make_win_config(temp.path());
    write_rust_payload(&cfg.install_root, "1.0.0");

    // Simulate a crashed delta update: `notes.txt` was modified and `added.txt` was created.
    fs::write(cfg.install_root.join("notes.txt"), "half-updated").unwrap();
    fs::write(cfg.install_root.join("added.txt"), "should-be-removed").unwrap();

    let delta_tx = cfg.state_root.join("transactions").join("delta-crash-1");
    let delta_backup = delta_tx.join("backup");
    fs::create_dir_all(&delta_backup).unwrap();
    fs::write(delta_backup.join("notes.txt"), "release 1.0.0").unwrap();
    let delta_journal = TransactionJournal {
        transaction_id: "delta-crash-1".to_owned(),
        kind: "delta".to_owned(),
        phase: "swapping".to_owned(),
        target_version: "1.1.0".to_owned(),
        install_root: cfg.install_root.display().to_string(),
        staging_dir: None,
        backup_dir: Some(delta_backup.display().to_string()),
        had_previous: true,
        is_legacy_migration: false,
        started_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        completed_at_utc: None,
        delta_backups: vec![
            DeltaBackupRecord {
                relative_path: "notes.txt".to_owned(),
                existed: true,
            },
            DeltaBackupRecord {
                relative_path: "added.txt".to_owned(),
                existed: false,
            },
        ],
    };
    fs::write(
        delta_tx.join("journal.json"),
        serde_json::to_vec_pretty(&delta_journal).unwrap(),
    )
    .unwrap();

    // Foreign journal pointing to another install root must be ignored completely.
    let foreign_root = temp.path().join("OtherInstall");
    write_rust_payload(&foreign_root, "9.9.9");
    let foreign_tx = cfg.state_root.join("transactions").join("foreign-1");
    fs::create_dir_all(&foreign_tx).unwrap();
    let foreign_journal = TransactionJournal {
        transaction_id: "foreign-1".to_owned(),
        kind: "full".to_owned(),
        phase: "rolling-back".to_owned(),
        target_version: "9.9.9".to_owned(),
        install_root: foreign_root.display().to_string(),
        staging_dir: None,
        backup_dir: None,
        had_previous: false,
        is_legacy_migration: false,
        started_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        completed_at_utc: None,
        delta_backups: Vec::new(),
    };
    fs::write(
        foreign_tx.join("journal.json"),
        serde_json::to_vec_pretty(&foreign_journal).unwrap(),
    )
    .unwrap();

    let recovery =
        recover_pending_transactions(&cfg.state_root, &cfg.install_root).expect("recover");
    assert_eq!(
        recovery.restored_transactions,
        vec!["delta-crash-1".to_owned()]
    );
    assert_eq!(
        fs::read_to_string(cfg.install_root.join("notes.txt")).unwrap(),
        "release 1.0.0"
    );
    assert!(!cfg.install_root.join("added.txt").exists());
    assert!(foreign_root.join("MyPowerTools.exe").is_file());

    // Simulate a crash during `verifying` when both `install_root` and `backup` exist.
    let verify_backup = temp.path().join("MyPowerTools.__backup__.verify-1");
    write_rust_payload(&verify_backup, "1.0.0");
    fs::write(
        cfg.install_root.join("MyPowerTools.exe"),
        "unverified-2.0.0",
    )
    .unwrap();
    let verify_tx = cfg.state_root.join("transactions").join("verify-1");
    fs::create_dir_all(&verify_tx).unwrap();
    let verify_journal = TransactionJournal {
        transaction_id: "verify-1".to_owned(),
        kind: "full".to_owned(),
        phase: "verifying".to_owned(),
        target_version: "2.0.0".to_owned(),
        install_root: cfg.install_root.display().to_string(),
        staging_dir: None,
        backup_dir: Some(verify_backup.display().to_string()),
        had_previous: true,
        is_legacy_migration: false,
        started_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        completed_at_utc: None,
        delta_backups: Vec::new(),
    };
    fs::write(
        verify_tx.join("journal.json"),
        serde_json::to_vec_pretty(&verify_journal).unwrap(),
    )
    .unwrap();

    // Non-terminal journal must not be pruned by stale sweep.
    clear_stale_ota_state(&cfg.state_root, &["1.0.0"], u64::MAX, 0).expect("sweep");
    assert!(verify_tx.join("journal.json").is_file());

    let recovery2 =
        recover_pending_transactions(&cfg.state_root, &cfg.install_root).expect("recover2");
    assert_eq!(recovery2.restored_transactions, vec!["verify-1".to_owned()]);
    assert_eq!(
        fs::read_to_string(cfg.install_root.join("MyPowerTools.exe")).unwrap(),
        "MyPowerTools.exe:1.0.0"
    );
    assert!(!verify_backup.exists());
}

#[test]
fn detects_version_pinned_rust_dev_layout_and_optional_capture_health() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg = make_win_config(temp.path());
    let pinned_dir = cfg.install_root.join("app-1.2.3");
    write_rust_payload(&pinned_dir, "1.2.3");
    fs::write(
        pinned_dir.join(DEV_OVERLAY_MARKER),
        r#"{"version":"1.2.3","mode":"rust-dev"}"#,
    )
    .unwrap();
    fs::write(
        cfg.install_root.join(ACTIVE_VERSION_POINTER_FILE),
        r#"{"appSubdir":"app-1.2.3","version":"1.2.3"}"#,
    )
    .unwrap();

    let detected =
        detect_existing_install(&cfg.install_root, &cfg.state_root, WINDOWS_RUST_EXECUTABLES);
    assert_eq!(
        detected,
        ExistingInstall::Rust {
            version: Some("1.2.3".to_owned()),
            missing_executables: vec![],
        }
    );

    assert!(WINDOWS_OPTIONAL_RUST_EXECUTABLES.is_empty());
    assert!(WINDOWS_RUST_EXECUTABLES.contains(&"mpt-capture.exe"));
    assert!(WINDOWS_RUST_EXECUTABLES.contains(&"mpt-maintenance.exe"));

    // Health check passes when all ten mandatory Windows executables are present.
    let complete = build_health_report(&pinned_dir, "1.2.3", WINDOWS_RUST_EXECUTABLES, None)
        .expect("health ok");
    assert!(complete.ok);
    assert_eq!(complete.failed_count, 0);
    assert_eq!(complete.checks.len(), WINDOWS_RUST_EXECUTABLES.len());

    // Manifest verification catches a corrupt/mismatched `mpt-capture.exe`.
    let capture_name = "mpt-capture.exe";
    let capture_bytes = b"native-capture-1.2.3";
    let manifest_with_capture = FileManifest {
        schema_version: 1,
        kind: FILE_MANIFEST_KIND.to_owned(),
        product: PRODUCT_NAME.to_owned(),
        version: "1.2.3".to_owned(),
        generated_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        file_count: 1,
        total_bytes: capture_bytes.len() as u64,
        files: vec![FileManifestEntry {
            path: capture_name.to_owned(),
            length: capture_bytes.len() as u64,
            sha256: mpt_updater::hash::sha256_bytes(capture_bytes),
        }],
    };
    let mismatched_capture = build_health_report(
        &pinned_dir,
        "1.2.3",
        WINDOWS_RUST_EXECUTABLES,
        Some(&manifest_with_capture),
    )
    .expect("health mismatch");
    assert!(!mismatched_capture.ok);
    assert_eq!(mismatched_capture.failed_count, 1);
    assert!(
        mismatched_capture
            .checks
            .iter()
            .any(|c| c.path == capture_name && !c.ok && c.detail == "hash-mismatch")
    );

    // Removing `mpt-capture.exe` fails health checks both with and without a manifest.
    fs::remove_file(pinned_dir.join(capture_name)).unwrap();
    let missing_with_manifest = build_health_report(
        &pinned_dir,
        "1.2.3",
        WINDOWS_RUST_EXECUTABLES,
        Some(&manifest_with_capture),
    )
    .expect("health missing with manifest");
    assert!(!missing_with_manifest.ok);
    assert_eq!(missing_with_manifest.failed_count, 1);
    assert!(
        missing_with_manifest
            .checks
            .iter()
            .any(|c| c.path == capture_name && !c.ok && c.detail == "missing")
    );

    let missing_without_manifest =
        build_health_report(&pinned_dir, "1.2.3", WINDOWS_RUST_EXECUTABLES, None)
            .expect("health missing without manifest");
    assert!(!missing_without_manifest.ok);
    assert_eq!(missing_without_manifest.failed_count, 1);
    assert!(
        missing_without_manifest
            .checks
            .iter()
            .any(|c| c.path == capture_name && !c.ok && c.detail == "missing")
    );

    fs::write(pinned_dir.join(capture_name), capture_bytes).unwrap();
    let valid_capture = build_health_report(
        &pinned_dir,
        "1.2.3",
        WINDOWS_RUST_EXECUTABLES,
        Some(&manifest_with_capture),
    )
    .expect("health ok");
    assert!(valid_capture.ok);
    assert_eq!(valid_capture.failed_count, 0);
    assert!(
        valid_capture
            .checks
            .iter()
            .any(|c| c.path == capture_name && c.ok && c.detail == "hash-ok")
    );
}

#[test]
fn pinned_layout_requires_capture_and_maintenance() {
    let temp = tempfile::tempdir().expect("tempdir");
    assert!(WINDOWS_OPTIONAL_RUST_EXECUTABLES.is_empty());

    let primary_exe = "MyPowerTools.exe";
    let primary_bytes = b"MyPowerTools.exe:1.2.3";
    let manifest_without_target = FileManifest {
        schema_version: 1,
        kind: FILE_MANIFEST_KIND.to_owned(),
        product: PRODUCT_NAME.to_owned(),
        version: "1.2.3".to_owned(),
        generated_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        file_count: 1,
        total_bytes: primary_bytes.len() as u64,
        files: vec![FileManifestEntry {
            path: primary_exe.to_owned(),
            length: primary_bytes.len() as u64,
            sha256: mpt_updater::hash::sha256_bytes(primary_bytes),
        }],
    };

    for required in ["mpt-capture.exe", "mpt-maintenance.exe"] {
        assert!(WINDOWS_RUST_EXECUTABLES.contains(&required));

        let case_root = temp.path().join(required.trim_end_matches(".exe"));
        let cfg = make_win_config(&case_root);
        let pinned_dir = cfg.install_root.join("app-1.2.3");
        write_rust_payload(&pinned_dir, "1.2.3");
        fs::write(
            pinned_dir.join(DEV_OVERLAY_MARKER),
            r#"{"version":"1.2.3","mode":"rust-dev"}"#,
        )
        .unwrap();
        fs::write(
            cfg.install_root.join(ACTIVE_VERSION_POINTER_FILE),
            r#"{"appSubdir":"app-1.2.3","version":"1.2.3"}"#,
        )
        .unwrap();

        assert_eq!(
            detect_existing_install(&cfg.install_root, &cfg.state_root, WINDOWS_RUST_EXECUTABLES),
            ExistingInstall::Rust {
                version: Some("1.2.3".to_owned()),
                missing_executables: vec![],
            }
        );
        let healthy = build_health_report(&pinned_dir, "1.2.3", WINDOWS_RUST_EXECUTABLES, None)
            .expect("baseline health ok");
        assert!(healthy.ok);
        assert_eq!(healthy.failed_count, 0);
        assert_eq!(healthy.checks.len(), WINDOWS_RUST_EXECUTABLES.len());

        // Removing either mandatory executable fails detection and health even without a manifest.
        fs::remove_file(pinned_dir.join(required)).unwrap();
        assert_eq!(
            detect_existing_install(&cfg.install_root, &cfg.state_root, WINDOWS_RUST_EXECUTABLES),
            ExistingInstall::Rust {
                version: Some("1.2.3".to_owned()),
                missing_executables: vec![required.to_owned()],
            }
        );

        let no_manifest = build_health_report(&pinned_dir, "1.2.3", WINDOWS_RUST_EXECUTABLES, None)
            .expect("health missing without manifest");
        assert!(!no_manifest.ok);
        assert_eq!(no_manifest.failed_count, 1);
        assert!(
            no_manifest
                .checks
                .iter()
                .any(|c| c.path == required && !c.ok && c.detail == "missing")
        );

        let partial_manifest = build_health_report(
            &pinned_dir,
            "1.2.3",
            WINDOWS_RUST_EXECUTABLES,
            Some(&manifest_without_target),
        )
        .expect("health missing with unrelated manifest");
        assert!(!partial_manifest.ok);
        assert_eq!(partial_manifest.failed_count, 1);
        assert!(
            partial_manifest
                .checks
                .iter()
                .any(|c| c.path == primary_exe && c.ok && c.detail == "hash-ok")
        );
        assert!(
            partial_manifest
                .checks
                .iter()
                .any(|c| c.path == required && !c.ok && c.detail == "missing")
        );

        fs::write(pinned_dir.join(required), format!("{required}:1.2.3")).unwrap();
        let restored = build_health_report(&pinned_dir, "1.2.3", WINDOWS_RUST_EXECUTABLES, None)
            .expect("restored health ok");
        assert!(restored.ok);
        assert_eq!(restored.failed_count, 0);
    }

    // Removing both mandatory executables together reports both as missing without a manifest.
    let both_root = temp.path().join("missing-both");
    let cfg = make_win_config(&both_root);
    let pinned_dir = cfg.install_root.join("app-1.2.3");
    write_rust_payload(&pinned_dir, "1.2.3");
    fs::write(
        pinned_dir.join(DEV_OVERLAY_MARKER),
        r#"{"version":"1.2.3","mode":"rust-dev"}"#,
    )
    .unwrap();
    fs::write(
        cfg.install_root.join(ACTIVE_VERSION_POINTER_FILE),
        r#"{"appSubdir":"app-1.2.3","version":"1.2.3"}"#,
    )
    .unwrap();
    fs::remove_file(pinned_dir.join("mpt-capture.exe")).unwrap();
    fs::remove_file(pinned_dir.join("mpt-maintenance.exe")).unwrap();

    assert_eq!(
        detect_existing_install(&cfg.install_root, &cfg.state_root, WINDOWS_RUST_EXECUTABLES),
        ExistingInstall::Rust {
            version: Some("1.2.3".to_owned()),
            missing_executables: vec![
                "mpt-maintenance.exe".to_owned(),
                "mpt-capture.exe".to_owned(),
            ],
        }
    );
    let missing_both = build_health_report(&pinned_dir, "1.2.3", WINDOWS_RUST_EXECUTABLES, None)
        .expect("health missing both");
    assert!(!missing_both.ok);
    assert_eq!(missing_both.failed_count, 2);
    for required in ["mpt-maintenance.exe", "mpt-capture.exe"] {
        assert!(
            missing_both
                .checks
                .iter()
                .any(|c| c.path == required && !c.ok && c.detail == "missing")
        );
    }
}

#[test]
fn update_lock_blocks_concurrent_acquisition_and_uninstall_retains_data() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg = make_win_config(temp.path());

    {
        let _lock1 = UpdateLock::acquire(&cfg.state_root).expect("first lock");
        assert!(matches!(
            UpdateLock::acquire(&cfg.state_root),
            Err(UpdaterError::Locked(_))
        ));
    }
    let _lock2 = UpdateLock::acquire(&cfg.state_root).expect("released lock reacquired");

    write_rust_payload(&cfg.install_root, "1.0.0");
    fs::create_dir_all(&cfg.data_root).unwrap();
    fs::write(cfg.data_root.join("keep.txt"), "safe").unwrap();
    let engine = OtaEngine::offline(cfg.clone());
    let report = engine
        .uninstall(&UninstallOptions {
            remove_data: false,
            force_custom_path: false,
            dry_run: false,
        })
        .expect("uninstall");
    assert!(!cfg.install_root.exists());
    assert!(report.data_retained);
    assert_eq!(
        fs::read_to_string(cfg.data_root.join("keep.txt")).unwrap(),
        "safe"
    );
}
