use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};

use mpt_storage::{
    BackupOptions, CommandHistoryQuery, HistoryBufferOptions, LegacyArtifactKind,
    LegacyConflictPolicy, LegacyMigrationAction, LegacyMigrationOptions, LegacyShortcutVersion,
    LogContext, LogRetentionPolicy, ModuleEventRecord, NotificationQuery, RollbackOptions,
    RuntimeProcessPolicyResult, SettingsPatch, ShortcutBinding, ShortcutDefinitionRef,
    ShortcutEdit, StorageError, Store, StoreOptions, canonical_tool_product_id, normalize_gesture,
    unique_hex_id,
};
use serde_json::{Map, Value, json};

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "mpt-storage-integration-{label}-{}",
            unique_hex_id()
        ));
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

#[test]
fn dotnet_wire_format_and_unknown_fields_round_trip() {
    let dir = TestDir::new("dotnet-compat");
    let store = Store::new(dir.path().to_path_buf());
    store.ensure_dirs().unwrap();

    // Seed fixtures matching exact .NET serializer output.
    fs::write(
        store.paths().settings.join("paste-image.settings.json"),
        r#"{
  "ModuleId": "paste-image",
  "Revision": 4,
  "ValuesJson": "{\"hotkey\":\"Ctrl+Shift+V\",\"unknownSetting\":42}",
  "UpdatedAt": "2026-10-01T12:00:00.1234567+00:00",
  "FutureEnvelope": { "tag": "keep-me" }
}"#,
    )
    .unwrap();
    fs::write(
        store.paths().modules_enabled_path(),
        r#"{
  "Revision": 2,
  "DisabledModules": ["OldTool"],
  "UpdatedAt": "2026-10-01T12:00:00.0000000+00:00",
  "DefaultMode": "allowlist",
  "EnabledModules": ["paste-image"],
  "FutureModuleFlag": true
}"#,
    )
    .unwrap();
    fs::write(
        store.paths().hotkeys_path(),
        r#"{
  "Revision": 3,
  "Overrides": [
    {
      "ModuleId": "paste-image",
      "HotkeyId": "upload",
      "Gesture": "Ctrl+Shift+V",
      "Disabled": false,
      "CommandArgsJson": "{\"mode\":\"fast\"}",
      "FutureOverride": "ok"
    }
  ],
  "UpdatedAt": "2026-10-01T12:00:00.0000000+00:00",
  "FutureHotkeyMeta": "preserved"
}"#,
    )
    .unwrap();
    fs::write(
        store.paths().tool_preferences_path(),
        r#"{
  "favoriteToolIds": ["paste-image"],
  "recentToolIds": ["paste-image"],
  "pinnedGroups": ["daily"]
}"#,
    )
    .unwrap();
    fs::write(
        store.paths().shell_preferences_path(),
        r#"{
  "theme": "  Light ",
  "accentColor": "blue"
}"#,
    )
    .unwrap();
    fs::write(
        store.paths().process_policies_path(),
        r#"{
  "Revision": 1,
  "Policies": [],
  "History": [],
  "UpdatedAt": "2026-10-01T12:00:00.0000000+00:00",
  "FuturePolicyMeta": "stay"
}"#,
    )
    .unwrap();

    // Mutate every store and verify unknown fields remain intact and PascalCase/camelCase match .NET.
    let mut patch = Map::new();
    patch.insert("quality".to_string(), json!(90));
    let updated_settings = store
        .update_settings(SettingsPatch::new("paste-image", 4, patch))
        .unwrap();
    assert_eq!(updated_settings.revision, 5);
    assert_eq!(updated_settings.values["unknownSetting"], 42);
    let raw_settings: Value = serde_json::from_str(
        &fs::read_to_string(store.paths().settings.join("paste-image.settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(raw_settings["FutureEnvelope"]["tag"], "keep-me");
    assert_eq!(raw_settings["Revision"], 5);

    assert!(store.is_module_enabled("PASTE-IMAGE").unwrap());
    assert!(!store.is_module_enabled("other-tool").unwrap());
    store.set_module_enabled("new-tool", true).unwrap();
    let raw_modules: Value =
        serde_json::from_str(&fs::read_to_string(store.paths().modules_enabled_path()).unwrap())
            .unwrap();
    assert_eq!(raw_modules["DefaultMode"], "allowlist");
    assert_eq!(raw_modules["FutureModuleFlag"], true);

    let defs = vec![ShortcutDefinitionRef {
        id: "paste-image.upload".to_string(),
        legacy_module_id: "paste-image".to_string(),
        legacy_hotkey_id: "upload".to_string(),
    }];
    let shortcut_cfg = store
        .update_shortcuts(
            3,
            &[ShortcutEdit {
                id: "paste-image.upload".to_string(),
                bindings: vec![ShortcutBinding::new("control+alt+p", "windows")],
                disabled: false,
                reset: false,
            }],
            &defs,
        )
        .unwrap();
    assert_eq!(shortcut_cfg.revision, 4);
    assert_eq!(
        normalize_gesture("control+alt+p").unwrap(),
        "Ctrl+Alt+P"
    );
    let raw_hotkeys: Value =
        serde_json::from_str(&fs::read_to_string(store.paths().hotkeys_path()).unwrap()).unwrap();
    assert_eq!(raw_hotkeys["FutureHotkeyMeta"], "preserved");
    assert_eq!(raw_hotkeys["Overrides"][0]["FutureOverride"], "ok");
    assert_eq!(raw_hotkeys["Overrides"][0]["CommandArgsJson"], r#"{"mode":"fast"}"#);

    store.set_favorite_tool("screenease", true).unwrap();
    let raw_prefs: Value = serde_json::from_str(
        &fs::read_to_string(store.paths().tool_preferences_path()).unwrap(),
    )
    .unwrap();
    assert_eq!(raw_prefs["pinnedGroups"], json!(["daily"]));

    assert_eq!(store.theme(), "light");
    store.set_theme("DARK").unwrap();
    let raw_shell: Value = serde_json::from_str(
        &fs::read_to_string(store.paths().shell_preferences_path()).unwrap(),
    )
    .unwrap();
    assert_eq!(raw_shell["theme"], "dark");
    assert_eq!(raw_shell["accentColor"], "blue");

    store
        .process_policies()
        .record(
            &RuntimeProcessPolicyResult {
                success: true,
                transport_kind: "grpc-ipc".to_string(),
                pool_key: "default".to_string(),
                state: "paused".to_string(),
                restart_policy: "paused".to_string(),
                message: "hold".to_string(),
                module_ids: vec!["paste-image".to_string()],
                expires_at: None,
            },
            "maintenance",
            "test",
            Some("2030-01-01T00:00:00Z"),
        )
        .unwrap();
    let raw_policy: Value = serde_json::from_str(
        &fs::read_to_string(store.paths().process_policies_path()).unwrap(),
    )
    .unwrap();
    assert_eq!(raw_policy["FuturePolicyMeta"], "stay");
    assert_eq!(raw_policy["Revision"], 2);
}

#[test]
fn product_id_normalizer_and_labels_work_together() {
    let dir = TestDir::new("prefs-labels");
    let store = Store::with_options(
        dir.path().to_path_buf(),
        StoreOptions {
            tool_product_id_normalizer: Some(Box::new(|id| {
                if id.eq_ignore_ascii_case("android-tools.notifications") {
                    "remote-notifications".to_string()
                } else {
                    id.trim().to_ascii_lowercase()
                }
            })),
            ..StoreOptions::default()
        },
    )
    .unwrap();

    store
        .set_favorite_tool("android-tools.notifications", true)
        .unwrap();
    assert!(store.tool_preferences().is_favorite("remote-notifications"));
    store.record_tool_opened("android-tools.notifications").unwrap();
    assert_eq!(
        store.tool_preferences_snapshot().recent_tool_ids,
        vec!["remote-notifications"]
    );

    store
        .set_label("remote-notifications", "Phone Notifications")
        .unwrap();
    assert_eq!(
        store.get_label("REMOTE-NOTIFICATIONS").as_deref(),
        Some("Phone Notifications")
    );
    assert_eq!(store.list_labels().len(), 1);
}

#[test]
fn notifications_command_history_events_and_log_retention() {
    let dir = TestDir::new("history-logs");
    let store = Store::with_options(
        dir.path().to_path_buf(),
        StoreOptions {
            log_max_message_chars: 120,
            log_max_file_bytes: 160,
            log_max_rotated_files: 2,
            max_events_per_module: 3,
            command_history_options: HistoryBufferOptions {
                max_entries: 10,
                max_bytes: 8192,
                max_record_bytes: 1024,
            },
            notification_history_options: HistoryBufferOptions {
                max_entries: 5,
                max_bytes: 8192,
                max_record_bytes: 1024,
            },
            ..StoreOptions::default()
        },
    )
    .unwrap();

    // Persistent notification read state hydrates a fresh NotificationCenter.
    let n1 = store.notifications().publish_with_id_and_time(
        "n-1",
        "2026-05-01T10:00:00Z",
        "mod-a",
        "warning",
        "Secret alert api-key=topsecret",
        "Body",
        false,
    );
    assert_eq!(n1.title, "Secret alert api-key=****");
    store.set_notification_read_state("n-1", true).unwrap();
    assert!(store.is_notification_read("n-1", Some("2026-05-01T10:00:00Z")));

    let reloaded = Store::new(dir.path().to_path_buf());
    reloaded.notifications().publish_with_id_and_time(
        "n-1",
        "2026-05-01T10:00:00Z",
        "mod-a",
        "warning",
        "Secret alert",
        "Body",
        false,
    );
    reloaded
        .notification_read_state()
        .hydrate_center(reloaded.notifications());
    assert_eq!(
        reloaded
            .notifications()
            .query(NotificationQuery {
                is_read: Some(true),
                ..NotificationQuery::default()
            })
            .len(),
        1
    );

    // Command history filters and redacts.
    store
        .command_history()
        .add_at("i1", "cmd.a", "mod-a", "running", "2026-05-01T10:00:00Z");
    store
        .command_history()
        .complete("i1", "succeeded", "Authorization: Bearer abc.def", None);
    let hits = store.command_history().query(CommandHistoryQuery {
        module_id: Some("mod-a"),
        state: Some("SUCCEEDED"),
        since: Some("2026-05-01T09:59:00Z"),
        until: Some("2026-05-01T10:01:00Z"),
        limit: Some(5),
    });
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].summary, "Authorization: ****");

    // Module events bounded history + cursor persistence.
    for seq in 1..=5u64 {
        let mut payload = Map::new();
        payload.insert("n".to_string(), json!(seq));
        store
            .record_module_event(&ModuleEventRecord {
                module_id: "mod-a".to_string(),
                seq,
                event_type: "tick".to_string(),
                time: "2026-05-01T10:00:00Z".to_string(),
                payload,
                extra: BTreeMap::new(),
            })
            .unwrap();
    }
    assert_eq!(store.module_events().cursor_for("mod-a").unwrap(), 5);
    assert_eq!(store.module_events().read_history("mod-a").unwrap().len(), 3);

    // Logs rotate and retain properly.
    for i in 0..5 {
        store
            .append_log(
                "pkg.a",
                "mod-a",
                "info",
                &format!("entry-{i} mpt://pair/secretToken_1234567890"),
                LogContext {
                    event_seq: Some(i),
                    ..LogContext::default()
                },
            )
            .unwrap();
    }
    let tail = store.tail_logs("mod-a", 10).unwrap();
    assert!(!tail.is_empty());
    assert!(tail.last().unwrap().message.contains("mpt://connection/****"));

    let retention = store
        .prune_logs(
            &LogRetentionPolicy {
                max_file_bytes: 0,
                max_rotated_files: 1,
                max_age: None,
                max_total_bytes: None,
            },
            SystemTime::now() + Duration::from_secs(1),
        )
        .unwrap();
    assert!(retention.kept_files >= 1);
}

#[test]
fn migration_rolls_back_and_invalidates_caches_on_failure() {
    let dir = TestDir::new("migration");
    let store = Store::new(dir.path().to_path_buf());
    store.ensure_dirs().unwrap();

    let mut initial_patch = Map::new();
    initial_patch.insert("version".to_string(), json!(1));
    store
        .update_settings(SettingsPatch::new("core", 1, initial_patch))
        .unwrap();
    store.set_theme("light").unwrap();
    store.set_module_enabled("core", true).unwrap();

    let err = store
        .run_migration("v1-to-v2", |s| {
            let mut p = Map::new();
            p.insert("version".to_string(), json!(2));
            s.update_settings(SettingsPatch::new("core", 2, p))?;
            s.set_theme("dark")?;
            s.write_json(Path::new("state/migrated-only.json"), &json!({ "ok": false }))?;
            Err(StorageError::invalid_input("boom mid-migration"))
        })
        .unwrap_err();
    match err {
        StorageError::Migration { rolled_back, .. } => assert!(rolled_back),
        other => panic!("expected Migration error, got {other:?}"),
    }

    // Caches must reflect the rolled-back state immediately without re-opening Store.
    assert_eq!(store.get_settings("core").unwrap().values["version"], 1);
    assert_eq!(store.theme(), "light");
    assert!(!dir.path().join("state/migrated-only.json").exists());

    // Succeeding migration keeps changes and records a restorable backup.
    let report = store
        .run_migration("v1-to-v2-ok", |s| {
            let mut p = Map::new();
            p.insert("version".to_string(), json!(2));
            s.update_settings(SettingsPatch::new("core", 2, p))?;
            Ok(())
        })
        .unwrap();
    assert_eq!(store.get_settings("core").unwrap().values["version"], 2);
    assert!(store.verify_backup(&report.backup_id).unwrap().valid);

    let _rollback = store
        .rollback_to_backup(&report.backup_id, &RollbackOptions::default())
        .unwrap();
    assert_eq!(store.get_settings("core").unwrap().values["version"], 1);

    let _b = store
        .create_backup("manual-1", &BackupOptions::default())
        .unwrap();
    let pruned = store.prune_backups(1).unwrap();
    assert!(!pruned.is_empty());
    assert_eq!(store.list_backups().unwrap().len(), 1);
}

#[test]
fn path_traversal_rejected_and_concurrent_access_is_consistent() {
    let dir = TestDir::new("concurrency");
    let store = Arc::new(Store::new(dir.path().to_path_buf()));
    store.ensure_dirs().unwrap();

    assert!(store.read_json::<Value>(Path::new("../outside.json")).is_err());
    assert!(store.get_settings("../escape").is_err());
    assert!(store.verify_backup("../escape").is_err());

    let mut handles = Vec::new();
    for worker in 0..4u64 {
        let s = Arc::clone(&store);
        handles.push(thread::spawn(move || {
            for step in 0..10u64 {
                s.append_log(
                    "pkg.worker",
                    "concurrent",
                    "info",
                    &format!("w={worker} s={step}"),
                    LogContext::default(),
                )
                .unwrap();
                s.record_tool_opened(&format!("tool-{worker}-{step}")).unwrap();
                s.set_label(&format!("k-{worker}"), &format!("Label {step}"))
                    .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(store.tail_logs("concurrent", 100).unwrap().len(), 40);
    assert_eq!(store.tool_preferences_snapshot().recent_tool_ids.len(), 20);
    assert_eq!(store.list_labels().len(), 4);

    // Ensure no orphaned temp files remain in state/ or logs/.
    for sub in ["state", "logs", "settings"] {
        let p = dir.path().join(sub);
        if p.exists() {
            for entry in fs::read_dir(p).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(!name.ends_with(".tmp"), "unexpected leftover temp file: {name}");
            }
        }
    }
}

#[test]
fn store_legacy_migration_plan_import_hydrate_clear_and_rollback() {
    let dir = TestDir::new("legacy-e2e");
    let legacy = dir.path().join("legacy");
    let target = dir.path().join("target");
    let write = |rel: &str, body: &str| {
        let p = legacy.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    };

    write(
        "settings/screenease.settings.json",
        r#"{"ModuleId":"screenease","Revision":3,"ValuesJson":"{\"activeProfileId\":\"long-read\",\"unknown\":7}","UpdatedAt":"2026-04-01T00:00:00Z","ExtraMeta":"keep"}"#,
    );
    write(
        "settings/tool-directories.json",
        r#"{"directories":["C:\\Dev\\ToolsA","C:\\Dev\\ToolsB"],"owner":"demo"}"#,
    );
    write(
        "state/modules.enabled.json",
        r#"{"Revision":2,"DisabledModules":["legacy-mod"],"UpdatedAt":"2026-04-01T00:00:00Z","DefaultMode":"allowlist","EnabledModules":["screenease","paste-image"]}"#,
    );
    write(
        "state/hotkeys.json",
        r#"{
  "Revision": 4,
  "Overrides": [
    {"ModuleId":"paste-image","HotkeyId":"upload","Gesture":"control+alt+v","Disabled":false,"CommandArgsJson":"{\"mode\":\"lan\"}","Bindings":[{"Gesture":"control+alt+v","Platform":"Windows"}]}
  ],
  "Shortcuts": [
    {"Id":"custom.tool.open","Bindings":[{"Gesture":"cmd+k","Platform":"macOS"}],"Disabled":false}
  ],
  "UpdatedAt": "2026-04-01T00:00:00Z"
}"#,
    );
    write(
        "state/tool-preferences.json",
        r#"{"favoriteToolIds":["remote-notifications-android","paste-image"],"recentToolIds":["adb-forwarder","remote-notifications-android"],"pinnedToolIds":["paste-image"],"toolOrder":["paste-image","adb-forwarder"],"pinnedGroups":["daily"]}"#,
    );
    write(
        "state/shell-preferences.json",
        r#"{"theme":"  light ","accent":"blue"}"#,
    );
    write(
        "state/labels.json",
        r#"{"revision":2,"labels":{"paste-image":"Quick Paste"},"scopes":{"device":{"dev-1":"Desk"}}}"#,
    );
    write(
        "state/runtime.process-policies.json",
        r#"{"Revision":2,"Policies":[{"TransportKind":"grpc-ipc","PoolKey":"pool-a","RestartPolicy":"paused","Reason":"maint","Source":"cli","ModuleIds":["m1"],"UpdatedAt":"2026-04-01T00:00:00Z"}],"History":[],"UpdatedAt":"2026-04-01T00:00:00Z"}"#,
    );
    write("state/module-events/cursors.json", r#"{"screenease":9}"#);
    write(
        "state/module-events/screenease.jsonl",
        "{\"ModuleId\":\"screenease\",\"Seq\":9,\"Type\":\"profile.applied\",\"Time\":\"2026-04-01T00:00:00Z\",\"Payload\":{\"profile\":\"long-read\"}}\n",
    );
    write(
        "state/notification-read-state.json",
        r#"{"revision":2,"readIds":["n-read"],"unreadIds":["n-unread"]}"#,
    );
    write(
        "state/notifications.json",
        r#"[
  {"Id":"n-read","Time":"2026-04-01T00:00:01Z","ModuleId":"screenease","Level":"info","Title":"Already read","Body":"apiKey=secret123","IsRead":false},
  {"Id":"n-unread","Time":"2026-04-01T00:00:02Z","ModuleId":"screenease","Level":"warning","Title":"Forced unread","Body":"ok","IsRead":true},
  {"Id":"n-keep","Time":"2026-04-01T00:00:03Z","ModuleId":"screenease","Level":"info","Title":"Keep read","Body":"ok","IsRead":true}
]"#,
    );
    write(
        "state/dev-source-mappings.json",
        r#"{"Enabled":true,"SyncOnRefresh":true,"Mappings":[{"Name":"ui","SourceDir":"src","TargetDir":"dst","ToolId":"paste-image","FilePatterns":["*.dll"]}]}"#,
    );
    write("state/mac-window-memory", "True");
    write("state/mac-exit-ui-on-close", "false");
    write(
        "state/modules/screenease/data/screenease-state.json",
        r#"{"ActiveProfileId":"long-read","Profiles":[{"Id":"long-read","Brightness":85}]}"#,
    );
    write("state/modules/screenease/cache/ignored.bin", "cache");
    write("state/hostcontrol.token", "never-migrate-this-token");
    write(
        "custom-tools/docs.mpt.json",
        r#"{"title":"Docs","url":"https://example.local/docs"}"#,
    );

    let store = Store::new(target.clone());
    // Seed a stale cached setting before migration so cache invalidation is verified too.
    assert_eq!(store.get_settings("screenease").unwrap().revision, 1);

    let opts = LegacyMigrationOptions {
        conflict_policy: LegacyConflictPolicy::MergePreferTarget,
        product_id_normalizer: Some(Box::new(canonical_tool_product_id)),
        ..LegacyMigrationOptions::default()
    };
    let plan = store.plan_legacy_migration(&legacy, &opts).unwrap();
    assert!(plan.has_changes());
    assert!(!target.exists()); // planning is strictly read-only
    assert_eq!(
        plan.items_for_kind(LegacyArtifactKind::Shortcuts)[0].shortcut_version,
        Some(LegacyShortcutVersion::HotkeysV2)
    );
    assert!(
        plan.excluded
            .iter()
            .any(|e| e.relative_path == "state/hostcontrol.token")
    );

    let report = store.import_legacy_migration(&legacy, &opts).unwrap();
    assert!(report.applied);
    assert!(report.backup_verified);
    assert!(report.post_write_verified);
    let backup_id = report.backup_id.clone().unwrap();
    assert!(store.verify_backup(&backup_id).unwrap().valid);

    // Cache invalidation lets reads observe migrated state immediately.
    let settings = store.get_settings("screenease").unwrap();
    assert_eq!(settings.revision, 3);
    assert_eq!(settings.values["activeProfileId"], "long-read");
    assert_eq!(settings.extra["ExtraMeta"], "keep");
    assert!(store.is_module_enabled("paste-image").unwrap());
    assert!(!store.is_module_enabled("other-mod").unwrap());
    assert_eq!(store.theme(), "light");
    assert_eq!(store.get_label("paste-image").as_deref(), Some("Quick Paste"));
    assert_eq!(
        store.labels().get_scoped("device", "dev-1").as_deref(),
        Some("Desk")
    );
    assert_eq!(store.module_events().cursor_for("screenease").unwrap(), 9);
    assert_eq!(
        store.tool_preferences_snapshot().favorite_tool_ids,
        vec!["remote-notifications", "paste-image"]
    );
    assert_eq!(
        store.tool_preferences_snapshot().extra["toolOrder"],
        json!(["paste-image", "adb-forwarder"])
    );
    assert_eq!(
        store.tool_preferences_snapshot().extra["pinnedToolIds"],
        json!(["paste-image"])
    );
    assert_eq!(store.read_shortcuts().unwrap().overrides.len(), 2);
    assert!(!target.join("state/hostcontrol.token").exists());
    assert!(!target.join("state/modules/screenease/cache/ignored.bin").exists());
    assert!(target.join("custom-tools/docs.mpt.json").exists());

    // Notification hydration applies explicit overrides while preserving archived isRead flags
    // when no override exists, and NotificationCenter::clear leaves eviction counters untouched.
    assert_eq!(store.hydrate_notifications().unwrap(), 3);
    let by_id: BTreeMap<String, _> = store
        .notifications()
        .list()
        .into_iter()
        .map(|n| (n.id.clone(), n))
        .collect();
    assert!(by_id["n-read"].is_read);
    assert_eq!(by_id["n-read"].body, "apiKey=****");
    assert!(!by_id["n-unread"].is_read);
    assert!(by_id["n-keep"].is_read);

    assert_eq!(store.notifications().clear(), 3);
    assert_eq!(store.notifications().count(), 0);
    assert_eq!(store.notifications().stats().evicted_count, 0);
    assert_eq!(store.notifications().stats().evicted_unread_count, 0);

    // Second plan/import is a strict idempotent no-op.
    let second_plan = store.plan_legacy_migration(&legacy, &opts).unwrap();
    assert!(second_plan.is_idempotent_noop());
    let second_report = store.import_legacy_migration(&legacy, &opts).unwrap();
    assert!(!second_report.applied);
    assert!(second_report.backup_id.is_none());

    // Rollback restores pre-import state and invalidates caches (including custom-tools).
    let rollback = store
        .rollback_to_backup(&backup_id, &RollbackOptions::default())
        .unwrap();
    assert!(rollback.safety_backup_id.is_some());
    assert_eq!(store.get_settings("screenease").unwrap().revision, 1);
    assert!(store.get_label("paste-image").is_none());
    assert!(!target.join("custom-tools/docs.mpt.json").exists());
    assert!(!target.join("state/legacy-migration-state.json").exists());
}

#[test]
fn keep_target_policy_reports_conflicts_without_overwriting_target() {
    let dir = TestDir::new("keep-target");
    let legacy = dir.path().join("legacy");
    let target = dir.path().join("target");
    fs::create_dir_all(legacy.join("state")).unwrap();
    fs::write(
        legacy.join("state/shell-preferences.json"),
        r#"{"theme":"dark"}"#,
    )
    .unwrap();

    let store = Store::new(target);
    store.set_theme("light").unwrap();

    let opts = LegacyMigrationOptions::default(); // KeepTarget
    let plan = store.plan_legacy_migration(&legacy, &opts).unwrap();
    assert!(!plan.has_changes());
    assert_eq!(
        plan.items_for_kind(LegacyArtifactKind::ShellPreferences)[0].action,
        LegacyMigrationAction::SkipConflict
    );

    let report = store.import_legacy_migration(&legacy, &opts).unwrap();
    assert!(!report.applied);
    assert!(report.backup_id.is_none());
    assert_eq!(store.theme(), "light");
}
