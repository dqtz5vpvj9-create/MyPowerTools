use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use mpt_updater::feed::{
    FeedSource, FeedTransport, LocalOnlyTransport, SelectedPackage, feed_base_url,
    find_release_asset_url, parse_and_validate_channel_feed, parse_and_validate_file_manifest,
    parse_feed_source, select_package,
};
use mpt_updater::hash::sha256_bytes;
use mpt_updater::layout::{DistributionMode, OSX_ARM64, OSX_X64, WINDOWS_X64};
use mpt_updater::signature::{
    EMBEDDED_PUBLIC_KEY_HEX, resolve_public_key, verify_feed_signature,
};
use mpt_updater::UpdaterError;

fn make_keypair(seed_byte: u8) -> (SigningKey, String) {
    let key = SigningKey::from_bytes(&[seed_byte; 32]);
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    (key, pub_hex)
}

fn sample_feed_json(version: &str, rid: &str, channel: &str, signed: bool) -> String {
    let full_asset = format!("MyPowerTools-{rid}.zip");
    let manifest_asset = format!("MyPowerTools-{rid}.manifest.json");
    serde_json::json!({
        "schemaVersion": 1,
        "kind": "mypowertools-ota-channel-feed",
        "product": "MyPowerTools",
        "channel": channel,
        "version": version,
        "publishedAtUtc": "2026-01-01T00:00:00Z",
        "full": {
            "asset": full_asset,
            "sha256": "a".repeat(64),
            "size": 1234,
            "manifestAsset": manifest_asset,
            "manifestSha256": "c".repeat(64)
        },
        "deltas": [],
        "signing": {
            "algorithm": "ed25519",
            "signed": signed,
            "publicKeyHex": "",
            "signatureAsset": ""
        }
    })
    .to_string()
}

#[test]
fn verifies_ed25519_signature_and_bom_stripping() {
    let (signing_key, pub_hex) = make_keypair(11);
    let (_, other_pub_hex) = make_keypair(22);
    let json = sample_feed_json("1.4.0", WINDOWS_X64, "stable", true);
    let sig_b64 = BASE64_STANDARD.encode(signing_key.sign(json.as_bytes()).to_bytes());

    verify_feed_signature(json.as_bytes(), Some(&sig_b64), &pub_hex, true, false)
        .expect("valid signature must pass");

    let mut with_bom = vec![0xEF, 0xBB, 0xBF];
    with_bom.extend_from_slice(json.as_bytes());
    verify_feed_signature(&with_bom, Some(&sig_b64), &pub_hex, true, false)
        .expect("UTF-8 BOM is dropped before verification");

    let tampered = json.replace("1.4.0", "1.4.1");
    assert!(matches!(
        verify_feed_signature(tampered.as_bytes(), Some(&sig_b64), &pub_hex, true, false),
        Err(UpdaterError::InvalidSignature(_))
    ));
    assert!(matches!(
        verify_feed_signature(json.as_bytes(), Some(&sig_b64), &other_pub_hex, true, false),
        Err(UpdaterError::InvalidSignature(_))
    ));
    assert!(matches!(
        verify_feed_signature(json.as_bytes(), None, &pub_hex, true, false),
        Err(UpdaterError::InvalidSignature(_))
    ));
    assert!(matches!(
        verify_feed_signature(json.as_bytes(), Some("!!bad-base64!!"), &pub_hex, true, false),
        Err(UpdaterError::InvalidSignature(_))
    ));
}

#[test]
fn unsigned_feed_requires_explicit_allow_unsigned() {
    let json = sample_feed_json("1.4.0", WINDOWS_X64, "stable", false);
    assert!(matches!(
        verify_feed_signature(json.as_bytes(), None, EMBEDDED_PUBLIC_KEY_HEX, false, false),
        Err(UpdaterError::UnsignedFeedRejected(_))
    ));
    verify_feed_signature(json.as_bytes(), None, EMBEDDED_PUBLIC_KEY_HEX, false, true)
        .expect("explicit allow_unsigned permits unsigned feed");
}

#[test]
fn public_key_resolution_precedence_and_embedded_repo_parity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let explicit_file = dir.path().join("explicit.txt");
    let state_dir = dir.path().join("ota-state");
    std::fs::create_dir_all(&state_dir).expect("mkdir");

    let (_, key_hex_1) = make_keypair(1);
    let (_, key_hex_2) = make_keypair(2);
    let (_, key_hex_3) = make_keypair(3);

    std::fs::write(&explicit_file, format!("{key_hex_2}\n")).expect("write");
    std::fs::write(state_dir.join("ota-signing-public-key.txt"), &key_hex_3).expect("write");

    assert_eq!(
        resolve_public_key(Some(&key_hex_1), Some(&explicit_file), Some(&state_dir)).unwrap(),
        key_hex_1
    );
    assert_eq!(
        resolve_public_key(None, Some(&explicit_file), Some(&state_dir)).unwrap(),
        key_hex_2
    );
    assert_eq!(
        resolve_public_key(None, None, Some(&state_dir)).unwrap(),
        key_hex_3
    );
    assert_eq!(
        resolve_public_key(None, None, None).unwrap(),
        EMBEDDED_PUBLIC_KEY_HEX
    );

    // Compare against the checked-in repository public key if present.
    let repo_key = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("ota-history")
        .join("ota-signing-public-key.txt");
    if repo_key.is_file() {
        let on_disk = std::fs::read_to_string(repo_key).expect("read repo key");
        assert_eq!(EMBEDDED_PUBLIC_KEY_HEX, on_disk.trim());
    }
}

#[test]
fn validates_feed_schema_platform_assets_and_delta_rules() {
    let win_feed = sample_feed_json("1.4.0", WINDOWS_X64, "stable", true);
    let parsed = parse_and_validate_channel_feed(
        win_feed.as_bytes(),
        "stable",
        WINDOWS_X64,
        DistributionMode::Full,
    )
    .expect("valid win feed");
    assert_eq!(parsed.version, "1.4.0");
    assert_eq!(parsed.full.asset, "MyPowerTools-win-x64.zip");

    // Wrong channel rejected.
    assert!(parse_and_validate_channel_feed(
        win_feed.as_bytes(),
        "nightly",
        WINDOWS_X64,
        DistributionMode::Full
    )
    .is_err());

    // Wrong platform asset rejected.
    assert!(parse_and_validate_channel_feed(
        win_feed.as_bytes(),
        "stable",
        OSX_ARM64,
        DistributionMode::Full
    )
    .is_err());

    // macOS rejects non-empty deltas array and non-array deltas object.
    let mut mac_val: serde_json::Value =
        serde_json::from_str(&sample_feed_json("1.4.0", OSX_ARM64, "stable", true)).unwrap();
    mac_val["deltas"] = serde_json::json!([{
        "fromVersion": "1.3.0",
        "fromManifestSha256": "b".repeat(64),
        "asset": "MyPowerTools-1.3.0-to-1.4.0.ota.zip",
        "sha256": "d".repeat(64),
        "size": 100
    }]);
    assert!(parse_and_validate_channel_feed(
        mac_val.to_string().as_bytes(),
        "stable",
        OSX_ARM64,
        DistributionMode::Full
    )
    .is_err());

    mac_val["deltas"] = serde_json::Value::Null;
    assert!(parse_and_validate_channel_feed(
        mac_val.to_string().as_bytes(),
        "stable",
        OSX_ARM64,
        DistributionMode::Full
    )
    .is_ok());

    mac_val["deltas"] = serde_json::json!({});
    assert!(parse_and_validate_channel_feed(
        mac_val.to_string().as_bytes(),
        "stable",
        OSX_X64,
        DistributionMode::Full
    )
    .is_err());
}

#[test]
fn selects_exact_delta_then_hash_fallback_then_full() {
    let h1 = sha256_bytes(b"manifest-1");
    let h2 = sha256_bytes(b"manifest-2");
    let feed_json = serde_json::json!({
        "schemaVersion": 1,
        "kind": "mypowertools-ota-channel-feed",
        "product": "MyPowerTools",
        "channel": "stable",
        "version": "1.4.0",
        "full": {
            "asset": "MyPowerTools-win-x64.zip",
            "sha256": "a".repeat(64),
            "size": 5000,
            "manifestAsset": "MyPowerTools-win-x64.manifest.json",
            "manifestSha256": "c".repeat(64)
        },
        "deltas": [
            {
                "fromVersion": "1.2.0",
                "fromManifestSha256": h1,
                "asset": "MyPowerTools-1.2.0-to-1.4.0.ota.zip",
                "sha256": "d".repeat(64),
                "size": 500
            },
            {
                "fromVersion": "1.3.0",
                "fromManifestSha256": h2,
                "asset": "MyPowerTools-1.3.0-to-1.4.0.ota.zip",
                "sha256": "e".repeat(64),
                "size": 400
            }
        ],
        "signing": { "algorithm": "ed25519", "signed": false }
    });
    let feed = parse_and_validate_channel_feed(
        feed_json.to_string().as_bytes(),
        "stable",
        WINDOWS_X64,
        DistributionMode::Full,
    )
    .expect("valid feed");

    let exact = select_package(&feed, Some(&h2), "1.3.0", WINDOWS_X64).unwrap();
    assert!(matches!(exact, SelectedPackage::Delta(d) if d.from_version == "1.3.0"));

    let by_hash = select_package(&feed, Some(&h1), "1.9.9", WINDOWS_X64).unwrap();
    assert!(matches!(by_hash, SelectedPackage::Delta(d) if d.from_version == "1.2.0"));

    let fallback = select_package(&feed, Some(&"f".repeat(64)), "1.3.0", WINDOWS_X64).unwrap();
    assert!(matches!(fallback, SelectedPackage::Full(_)));

    // macOS never picks delta even if present in struct.
    let mac_choice = select_package(&feed, Some(&h2), "1.3.0", OSX_ARM64).unwrap();
    assert!(matches!(mac_choice, SelectedPackage::Full(_)));
}

#[test]
fn parses_manifests_release_urls_and_refuses_live_network_in_offline_transport() {
    let manifest_json = serde_json::json!({
        "schemaVersion": 1,
        "kind": "mypowertools-ota-file-manifest",
        "product": "MyPowerTools",
        "version": "1.4.0",
        "files": [
            { "path": "MyPowerTools.exe", "length": 10, "sha256": "a".repeat(64) }
        ]
    });
    assert!(parse_and_validate_file_manifest(manifest_json.to_string().as_bytes(), Some("1.4.0")).is_ok());
    assert!(parse_and_validate_file_manifest(manifest_json.to_string().as_bytes(), Some("1.4.1")).is_err());

    let releases = serde_json::json!([
        { "assets": [{ "name": "channel-nightly.json", "browser_download_url": "https://example.test/n/channel-nightly.json" }] }
    ]);
    assert_eq!(
        find_release_asset_url(&releases, "channel-nightly.json").as_deref(),
        Some("https://example.test/n/channel-nightly.json")
    );
    assert_eq!(
        feed_base_url("https://example.test/n/channel-nightly.json"),
        "https://example.test/n"
    );

    assert!(matches!(
        parse_feed_source("ftp://example.test/releases"),
        Err(UpdaterError::UnsupportedSource(_))
    ));
    let remote = parse_feed_source("https://example.test/channel-stable.json").unwrap();
    assert!(matches!(remote, FeedSource::RemoteHttp(_)));
    assert!(matches!(
        LocalOnlyTransport.fetch_feed(&remote),
        Err(UpdaterError::NetworkDisabled(_))
    ));
}
