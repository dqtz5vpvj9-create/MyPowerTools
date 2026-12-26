#![cfg(feature = "backend")]

use mpt_audio_relay::locator::{
    ProductRegistration, find_installation, matches_process_name, parse_display_icon,
    parse_info_plist_version,
};
use mpt_audio_relay::{DOWNLOADS_URL, MICROPHONE_GUIDE_URL, SEND_AUDIO_GUIDE_URL, execute};
use serde_json::json;

#[test]
fn locator_deduplicates_case_insensitively_and_falls_back_to_known_paths() {
    let fallback = r"C:\Users\demo\AppData\Local\Programs\AudioRelay\AudioRelay.exe";
    let installation = find_installation(
        &[ProductRegistration {
            install_location: Some(r"C:\Missing\AudioRelay".to_string()),
            display_icon: Some(r#""C:\missing\audiorelay.exe",0"#.to_string()),
            display_version: Some("0.1.0".to_string()),
        }],
        &[fallback.to_string(), fallback.to_ascii_lowercase()],
        |path| path.eq_ignore_ascii_case(fallback),
        |_| Some("0.27.5".to_string()),
    )
    .expect("fallback installation should match");

    assert_eq!(installation.executable_path, fallback);
    assert_eq!(installation.version, "0.27.5");
}

#[test]
fn display_icon_and_plist_edge_cases() {
    assert_eq!(
        parse_display_icon(Some(r#""C:\Apps\AR.exe", 2"#)).as_deref(),
        Some(r"C:\Apps\AR.exe")
    );
    assert_eq!(
        parse_display_icon(Some(r"C:\Apps\with,comma.exe")).as_deref(),
        Some(r"C:\Apps\with,comma.exe")
    );
    let xml = "<dict><key>CFBundleShortVersionString</key><string>1.2.3 &amp; rc1</string></dict>";
    assert_eq!(parse_info_plist_version(xml).as_deref(), Some("1.2.3 & rc1"));

    let wrong_type = "<dict><key>CFBundleShortVersionString</key><integer>1</integer><key>Other</key><string>wrong</string></dict>";
    assert_eq!(parse_info_plist_version(wrong_type), None);

    assert!(matches_process_name(
        "/Applications/AudioRelay.app/Contents/MacOS/AudioRelay",
        "AudioRelay"
    ));
    assert!(!matches_process_name(
        "/Applications/AudioRelayHelper.app/Contents/MacOS/AudioRelayHelper",
        "AudioRelay"
    ));
}

#[tokio::test]
async fn execute_snapshot_has_stable_schema_and_official_urls() {
    let root = std::env::temp_dir().join("mpt-audio-relay-parity-test");
    let snap = execute(&root, "audio-relay.snapshot", json!({}))
        .await
        .expect("snapshot should succeed without live installation");
    assert!(snap.get("platform").and_then(|v| v.as_str()).is_some());
    assert!(snap.get("installed").and_then(|v| v.as_bool()).is_some());
    assert!(snap.get("running").and_then(|v| v.as_bool()).is_some());
    assert!(snap.get("processIds").and_then(|v| v.as_array()).is_some());
    assert_eq!(snap["downloadsUrl"], DOWNLOADS_URL);
    assert_eq!(snap["sendAudioGuideUrl"], SEND_AUDIO_GUIDE_URL);
    assert_eq!(snap["microphoneGuideUrl"], MICROPHONE_GUIDE_URL);
}

#[tokio::test]
async fn execute_rejects_unexpected_arguments() {
    let root = std::env::temp_dir().join("mpt-audio-relay-parity-test");
    let err = execute(&root, "audio-relay.health", json!({"foo": "bar"}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("不接受参数"));
}
