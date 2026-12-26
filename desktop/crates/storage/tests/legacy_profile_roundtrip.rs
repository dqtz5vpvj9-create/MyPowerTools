use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use mpt_storage::{
    LegacyArtifactKind, LegacyMigrationAction, LegacyMigrationOptions, LegacyShortcutVersion,
    Store, canonical_tool_product_id, unique_hex_id,
};
use serde_json::json;

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("mpt-legacy-roundtrip-{label}-{}", unique_hex_id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileSnapshot {
    bytes: Vec<u8>,
    modified: Option<SystemTime>,
}

fn write_file(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Option<FileSnapshot>> {
    let mut out = BTreeMap::new();
    collect_snapshot(root, root, &mut out);
    out
}

fn collect_snapshot(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<FileSnapshot>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        let rel = path.strip_prefix(root).unwrap().to_path_buf();
        if meta.is_dir() {
            out.insert(rel, None);
            collect_snapshot(root, &path, out);
        } else {
            out.insert(
                rel,
                Some(FileSnapshot {
                    bytes: fs::read(&path).unwrap(),
                    modified: meta.modified().ok(),
                }),
            );
        }
    }
}

#[test]
fn legacy_profile_roundtrip_is_idempotent_and_preserves_source_and_edits() {
    let dir = TestDir::new("keep-target");
    let legacy = dir.path().join("legacy-dotnet");
    let target = dir.path().join("rust-root");

    // Actual legacy .NET shapes: ShellToolPreferencesStore (camelCase), HotkeyStore v1
    // (PascalCase, no Shortcuts/Bindings fields), and ShellAppearanceService (compact JSON).
    write_file(
        &legacy.join("state/tool-preferences.json"),
        r#"{"favoriteToolIds":["remote-notifications-android","paste-image","PASTE-IMAGE"],"recentToolIds":["adb-forwarder","remote-notifications-android"],"pinnedGroups":["daily"]}"#,
    );
    write_file(
        &legacy.join("state/hotkeys.json"),
        r#"{"Revision":2,"Overrides":[{"ModuleId":"paste-image","HotkeyId":"upload","Gesture":"control+shift+v","Disabled":false,"CommandArgsJson":"{\"mode\":\"lan\"}"}],"UpdatedAt":"2026-04-01T12:00:00.1234567+00:00"}"#,
    );
    write_file(&legacy.join("state/shell-preferences.json"), r#"{"theme":"light"}"#);
    write_file(&legacy.join("state/hostcontrol.token"), "never-migrate-token");

    let legacy_before = snapshot_tree(&legacy);
    let store = Store::new(target.clone());
    let opts = LegacyMigrationOptions {
        product_id_normalizer: Some(Box::new(canonical_tool_product_id)),
        ..LegacyMigrationOptions::default()
    };

    // Planning is strictly read-only on both source and brand new target root.
    let plan = store.plan_legacy_migration(&legacy, &opts).unwrap();
    assert!(plan.source_exists);
    assert!(plan.has_changes());
    assert!(!target.exists());
    assert_eq!(
        plan.items_for_kind(LegacyArtifactKind::Shortcuts)[0].shortcut_version,
        Some(LegacyShortcutVersion::HotkeysV1)
    );
    assert!(plan.excluded.iter().any(|e| e.relative_path == "state/hostcontrol.token"));
    assert_eq!(snapshot_tree(&legacy), legacy_before);

    // First import into the brand new Rust root.
    let report = store.import_legacy_migration(&legacy, &opts).unwrap();
    assert!(report.applied);
    assert!(report.backup_verified);
    assert!(report.post_write_verified);
    assert_eq!(report.marker_path.as_deref(), Some("state/legacy-migration-state.json"));
    let backup_id = report.backup_id.as_deref().unwrap();
    assert!(store.verify_backup(backup_id).unwrap().valid);
    assert!(!target.join("state/hostcontrol.token").exists());

    let prefs = store.tool_preferences_snapshot();
    assert_eq!(prefs.favorite_tool_ids, vec!["remote-notifications", "paste-image"]);
    assert_eq!(prefs.recent_tool_ids, vec!["adb-forwarder", "remote-notifications"]);
    assert_eq!(prefs.extra["pinnedGroups"], json!(["daily"]));

    let hotkey = store.get_hotkey("paste-image", "upload").unwrap().unwrap();
    assert_eq!(hotkey.gesture, "Ctrl+Shift+V");
    assert!(!hotkey.disabled);
    assert_eq!(hotkey.command_args_json, r#"{"mode":"lan"}"#);
    assert!(hotkey.bindings.is_none());
    assert!(!hotkey.use_default_bindings);
    assert_eq!(store.read_shortcuts().unwrap().overrides[0].id, "paste-image.upload");
    assert_eq!(store.theme(), "light");
    assert_eq!(snapshot_tree(&legacy), legacy_before);

    // Immediate re-run is an idempotent no-op with zero target or source writes.
    let target_after_first = snapshot_tree(&target);
    let second_plan = store.plan_legacy_migration(&legacy, &opts).unwrap();
    assert!(second_plan.is_idempotent_noop());
    let second_report = store.import_legacy_migration(&legacy, &opts).unwrap();
    assert!(!second_report.applied);
    assert!(second_report.backup_id.is_none());
    assert!(second_report.written_paths.is_empty());
    assert!(second_report.marker_path.is_none());
    assert_eq!(snapshot_tree(&target), target_after_first);
    assert_eq!(snapshot_tree(&legacy), legacy_before);

    // Edit migrated state, then confirm default KeepTarget re-run leaves edits untouched.
    store.set_favorite_tool("paste-image", false).unwrap();
    store.set_favorite_tool("screenease", true).unwrap();
    store
        .set_hotkey("paste-image", "upload", "Ctrl+Alt+U", true, r#"{"mode":"usb"}"#)
        .unwrap();
    store.set_theme("dark").unwrap();
    let target_after_edit = snapshot_tree(&target);

    let conflict_plan = store.plan_legacy_migration(&legacy, &opts).unwrap();
    assert!(conflict_plan.is_idempotent_noop());
    for kind in [
        LegacyArtifactKind::ToolPreferences,
        LegacyArtifactKind::Shortcuts,
        LegacyArtifactKind::ShellPreferences,
    ] {
        assert_eq!(
            conflict_plan.items_for_kind(kind)[0].action,
            LegacyMigrationAction::SkipConflict
        );
    }
    let conflict_report = store.import_legacy_migration(&legacy, &opts).unwrap();
    assert!(!conflict_report.applied);
    assert!(conflict_report.backup_id.is_none());
    assert!(conflict_report.written_paths.is_empty());
    assert_eq!(snapshot_tree(&target), target_after_edit);
    assert_eq!(snapshot_tree(&legacy), legacy_before);

    let edited_prefs = store.tool_preferences_snapshot();
    assert_eq!(edited_prefs.favorite_tool_ids, vec!["remote-notifications", "screenease"]);
    let edited_hotkey = store.get_hotkey("paste-image", "upload").unwrap().unwrap();
    assert_eq!(edited_hotkey.gesture, "Ctrl+Alt+U");
    assert!(edited_hotkey.disabled);
    assert_eq!(edited_hotkey.command_args_json, r#"{"mode":"usb"}"#);
    assert_eq!(store.theme(), "dark");
}
