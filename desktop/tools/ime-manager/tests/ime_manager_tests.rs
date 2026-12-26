#![cfg(feature = "backend")]

use mpt_ime_manager::models::{
    InputMethodConflictKind, InputMethodInfo, InputMethodPlan, InputMethodReadOptions,
    InputMethodSnapshot, RuntimeError, SwitchHotkey, SwitchHotkeys, format_unix_secs_rfc3339,
};
use mpt_ime_manager::platform::{
    UnsupportedPlatform, is_non_keyboard_service, merge_enabled_order, parse_hotkey, should_offer,
};
use mpt_ime_manager::planner::{
    InputMethodCatalog, InputMethodPlatform, InputMethodPlanner, merge_managed_tip_strings,
};
use mpt_ime_manager::remap;
use mpt_ime_manager::runtime::{COMMAND_APPLY, COMMAND_HEALTH, COMMAND_SNAPSHOT, execute_with_platform};
use mpt_ime_manager::store;
use mpt_ime_manager::tip::{Guid, ParsedTipString, TipKind};
use serde_json::json;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

const EN_US: &str = "0409:00000409";
const ZH_CN_KB: &str = "0804:00000804";
const MS_PINYIN: &str =
    "0804:{A028AE76-01B1-46C2-99C4-ACD9858AE02F}{B5FE1F02-D5F2-4445-9C03-C568F23C99A1}";

fn temp_root(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("mpt-ime-manager-{prefix}-{pid}-{seq}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp root");
    dir
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sample_snapshot() -> InputMethodSnapshot {
    InputMethodSnapshot {
        platform: "windows".to_owned(),
        enabled: vec![
            InputMethodInfo {
                tip_string: ZH_CN_KB.to_owned(),
                language_id: 0x0804,
                language_name: "中文(简体)".to_owned(),
                display_name: "中文(简体) - 美式键盘".to_owned(),
                kind: TipKind::KeyboardLayout,
                is_enabled: true,
                is_default: true,
                processor_clsid: Guid::EMPTY,
                profile_guid: Guid::EMPTY,
                keyboard_layout_id: 0x0000_0804,
            },
            InputMethodInfo {
                tip_string: EN_US.to_owned(),
                language_id: 0x0409,
                language_name: "英语(美国)".to_owned(),
                display_name: "美式键盘".to_owned(),
                kind: TipKind::KeyboardLayout,
                is_enabled: true,
                is_default: false,
                processor_clsid: Guid::EMPTY,
                profile_guid: Guid::EMPTY,
                keyboard_layout_id: 0x0000_0409,
            },
        ],
        available: vec![InputMethodInfo {
            tip_string: MS_PINYIN.to_owned(),
            language_id: 0x0804,
            language_name: "中文(简体)".to_owned(),
            display_name: "微软拼音".to_owned(),
            kind: TipKind::TextService,
            is_enabled: false,
            is_default: false,
            processor_clsid: Guid::parse_hyphenated("A028AE76-01B1-46C2-99C4-ACD9858AE02F")
                .unwrap(),
            profile_guid: Guid::parse_hyphenated("B5FE1F02-D5F2-4445-9C03-C568F23C99A1").unwrap(),
            keyboard_layout_id: 0,
        }],
        default_tip_string: Some(ZH_CN_KB.to_owned()),
        hotkeys: SwitchHotkeys::WINDOWS_DEFAULT,
        win_space_maps_to_shift: false,
    }
}

struct FakePlatform {
    snapshot: RefCell<InputMethodSnapshot>,
    enabled_calls: RefCell<Vec<String>>,
    disabled_calls: RefCell<Vec<String>>,
    order_calls: RefCell<Vec<Vec<String>>>,
    default_calls: RefCell<Vec<String>>,
    hotkey_calls: RefCell<Vec<SwitchHotkeys>>,
    notifications: RefCell<usize>,
    fail_disable: RefCell<Option<String>>,
    fail_hotkeys: RefCell<Option<String>>,
}

impl FakePlatform {
    fn new(snapshot: InputMethodSnapshot) -> Self {
        Self {
            snapshot: RefCell::new(snapshot),
            enabled_calls: RefCell::new(Vec::new()),
            disabled_calls: RefCell::new(Vec::new()),
            order_calls: RefCell::new(Vec::new()),
            default_calls: RefCell::new(Vec::new()),
            hotkey_calls: RefCell::new(Vec::new()),
            notifications: RefCell::new(0),
            fail_disable: RefCell::new(None),
            fail_hotkeys: RefCell::new(None),
        }
    }

    fn all_items(&self) -> HashMap<String, InputMethodInfo> {
        let snap = self.snapshot.borrow();
        snap.enabled
            .iter()
            .chain(&snap.available)
            .map(|i| (i.tip_string.to_ascii_uppercase(), i.clone()))
            .collect()
    }
}

impl InputMethodPlatform for FakePlatform {
    fn is_supported(&self) -> bool {
        true
    }

    fn read_snapshot(
        &self,
        _options: InputMethodReadOptions,
    ) -> anyhow::Result<InputMethodSnapshot> {
        Ok(self.snapshot.borrow().clone())
    }

    fn enable(&self, tip_string: &str) -> anyhow::Result<()> {
        self.enabled_calls.borrow_mut().push(tip_string.to_owned());
        let lookup = self.all_items();
        let mut snap = self.snapshot.borrow_mut();
        if !snap
            .enabled
            .iter()
            .any(|i| i.tip_string.eq_ignore_ascii_case(tip_string))
            && let Some(mut item) = lookup.get(&tip_string.to_ascii_uppercase()).cloned()
        {
            item.is_enabled = true;
            item.is_default = false;
            snap.enabled.push(item);
            snap.available
                .retain(|i| !i.tip_string.eq_ignore_ascii_case(tip_string));
        }
        Ok(())
    }

    fn disable(&self, tip_string: &str) -> anyhow::Result<()> {
        if let Some(msg) = self.fail_disable.borrow().clone() {
            anyhow::bail!(msg);
        }
        self.disabled_calls.borrow_mut().push(tip_string.to_owned());
        let lookup = self.all_items();
        let mut snap = self.snapshot.borrow_mut();
        snap.enabled
            .retain(|i| !i.tip_string.eq_ignore_ascii_case(tip_string));
        if !snap
            .available
            .iter()
            .any(|i| i.tip_string.eq_ignore_ascii_case(tip_string))
            && let Some(mut item) = lookup.get(&tip_string.to_ascii_uppercase()).cloned()
        {
            item.is_enabled = false;
            item.is_default = false;
            snap.available.push(item);
        }
        Ok(())
    }

    fn write_enabled_order(&self, enabled_tip_strings: &[String]) -> anyhow::Result<()> {
        self.order_calls
            .borrow_mut()
            .push(enabled_tip_strings.to_vec());
        let lookup = self.all_items();
        let mut snap = self.snapshot.borrow_mut();
        let default_tip = snap.default_tip_string.clone();
        snap.enabled = enabled_tip_strings
            .iter()
            .filter_map(|tip| {
                let mut item = lookup.get(&tip.to_ascii_uppercase())?.clone();
                item.is_enabled = true;
                item.is_default = default_tip
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case(tip));
                Some(item)
            })
            .collect();
        snap.available = lookup
            .into_values()
            .filter(|i| {
                !enabled_tip_strings
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(&i.tip_string))
            })
            .map(|mut i| {
                i.is_enabled = false;
                i.is_default = false;
                i
            })
            .collect();
        Ok(())
    }

    fn set_default(&self, tip_string: &str) -> anyhow::Result<()> {
        self.default_calls.borrow_mut().push(tip_string.to_owned());
        let mut snap = self.snapshot.borrow_mut();
        snap.default_tip_string = Some(tip_string.to_owned());
        for item in &mut snap.enabled {
            item.is_default = item.tip_string.eq_ignore_ascii_case(tip_string);
        }
        Ok(())
    }

    fn set_hotkeys(&self, hotkeys: SwitchHotkeys) -> anyhow::Result<()> {
        if let Some(msg) = self.fail_hotkeys.borrow().clone() {
            anyhow::bail!(msg);
        }
        self.hotkey_calls.borrow_mut().push(hotkeys);
        self.snapshot.borrow_mut().hotkeys = hotkeys;
        Ok(())
    }

    fn notify_changed(&self) -> anyhow::Result<()> {
        *self.notifications.borrow_mut() += 1;
        Ok(())
    }
}

#[test]
fn tip_strings_canonicalize_keyboard_and_text_service_forms() {
    let kb = ParsedTipString::try_parse("0x0409:0x00000409").unwrap();
    assert_eq!(kb.canonical, EN_US);
    assert_eq!(kb.kind, TipKind::KeyboardLayout);
    assert_eq!(kb.language_id, 0x0409);
    assert_eq!(kb.keyboard_layout_id, 0x0000_0409);

    let tip = ParsedTipString::try_parse(
        "0804:{a028ae76-01b1-46c2-99c4-acd9858ae02f}{b5fe1f02-d5f2-4445-9c03-c568f23c99a1}",
    )
    .unwrap();
    assert_eq!(tip.kind, TipKind::TextService);
    assert_eq!(tip.canonical, MS_PINYIN);

    assert!(ParsedTipString::try_parse("not-a-tip").is_none());
    assert!(ParsedTipString::try_parse("").is_none());
    assert!(ParsedTipString::try_parse(&"0".repeat(300)).is_none());
}

#[test]
fn assembly_item_and_registry_formats_round_trip() {
    for raw in [EN_US, ZH_CN_KB, "040A:0000040A", "0411:E0010411"] {
        let parsed = ParsedTipString::try_parse(raw).unwrap();
        let asm = parsed.to_assembly_item_value();
        assert_eq!(asm.len(), 76);
        let restored = ParsedTipString::try_parse_assembly_item(parsed.language_id, &asm).unwrap();
        assert_eq!(parsed, restored);

        let preload = parsed.preload_value();
        assert_eq!(preload.len(), 8);
        assert_eq!(
            ParsedTipString::try_parse_preload_value(&preload).unwrap(),
            parsed.canonical
        );
    }

    let tip = ParsedTipString::try_parse(MS_PINYIN).unwrap();
    let asm = tip.to_assembly_item_value();
    assert_eq!(
        ParsedTipString::try_parse_assembly_item(0x0804, &asm).unwrap(),
        tip
    );
    assert_eq!(tip.preload_value(), "00000804");
    assert_eq!(
        ParsedTipString::try_parse_preload_value("00000804").unwrap(),
        ZH_CN_KB
    );

    // Decimal preload value must not match hex 0409.
    assert_ne!(
        ParsedTipString::try_parse_preload_value("00001033").unwrap(),
        EN_US
    );

    for lang in [0x0409u16, 0x0804u16, 0x0C0Au16] {
        let value = ParsedTipString::sort_order_language_value(lang);
        assert_eq!(value.len(), 8);
        assert_eq!(ParsedTipString::try_parse_language_key(&value), Some(lang));
    }
    assert_eq!(
        ParsedTipString::try_parse_language_key("0x0804"),
        Some(0x0804)
    );
}

#[test]
fn planner_adds_reorders_defaults_and_rejects_empty_list() {
    let snapshot = sample_snapshot();
    let catalog = InputMethodPlanner::catalog_set(&snapshot);
    let mut plan = InputMethodPlanner::from_snapshot(&snapshot).unwrap();

    assert_eq!(plan.enabled_tip_strings, vec![ZH_CN_KB, EN_US]);
    assert_eq!(plan.default_tip_string, ZH_CN_KB);

    plan = InputMethodPlanner::add(&plan, MS_PINYIN, &catalog).unwrap();
    assert_eq!(plan.enabled_tip_strings.len(), 3);

    plan = InputMethodPlanner::move_item(&plan, EN_US, -1, &catalog).unwrap();
    assert_eq!(plan.enabled_tip_strings[0], EN_US);

    plan = InputMethodPlanner::set_default(&plan, EN_US, &catalog).unwrap();
    assert_eq!(plan.default_tip_string, EN_US);

    plan = InputMethodPlanner::remove(&plan, ZH_CN_KB, &catalog).unwrap();
    plan = InputMethodPlanner::remove(&plan, MS_PINYIN, &catalog).unwrap();
    assert_eq!(plan.enabled_tip_strings, vec![EN_US]);

    let err = InputMethodPlanner::remove(&plan, EN_US, &catalog).unwrap_err();
    assert!(err.contains("至少保留"));
}

#[test]
fn catalog_apply_performs_minimal_mutation_and_updates_platform() {
    let snapshot = sample_snapshot();
    let platform = FakePlatform::new(snapshot.clone());
    let catalog = InputMethodCatalog::new(&platform);

    // No-op plan skips all writes and notification.
    let same_plan = InputMethodPlanner::from_snapshot(&snapshot).unwrap();
    let noop = catalog
        .apply(
            &same_plan,
            InputMethodReadOptions::default(),
            Some(&same_plan),
            None::<fn(&InputMethodSnapshot, &InputMethodPlan) -> anyhow::Result<()>>,
            None::<fn() -> anyhow::Result<()>>,
        )
        .unwrap();
    assert!(!noop.diff.has_changes());
    assert!(platform.enabled_calls.borrow().is_empty());
    assert!(platform.order_calls.borrow().is_empty());
    assert_eq!(*platform.notifications.borrow(), 0);

    // Hotkey-only change does not rewrite order/default/enable/disable.
    let hotkey_plan = InputMethodPlan {
        hotkeys: SwitchHotkeys {
            language_hotkey: SwitchHotkey::GraveAccent,
            layout_hotkey: SwitchHotkey::NotAssigned,
        },
        ..same_plan.clone()
    };
    let hk_res = catalog
        .apply(
            &hotkey_plan,
            InputMethodReadOptions::default(),
            Some(&same_plan),
            None::<fn(&InputMethodSnapshot, &InputMethodPlan) -> anyhow::Result<()>>,
            None::<fn() -> anyhow::Result<()>>,
        )
        .unwrap();
    assert!(hk_res.diff.hotkeys_changed);
    assert!(platform.enabled_calls.borrow().is_empty());
    assert!(platform.disabled_calls.borrow().is_empty());
    assert!(platform.order_calls.borrow().is_empty());
    assert!(platform.default_calls.borrow().is_empty());
    assert_eq!(platform.hotkey_calls.borrow().len(), 1);
    assert_eq!(*platform.notifications.borrow(), 1);

    // Membership change enables, disables, reorders, sets default, notifies.
    let full_plan = InputMethodPlan {
        enabled_tip_strings: vec![ZH_CN_KB.to_owned(), MS_PINYIN.to_owned()],
        default_tip_string: ZH_CN_KB.to_owned(),
        hotkeys: SwitchHotkeys {
            language_hotkey: SwitchHotkey::CtrlShift,
            layout_hotkey: SwitchHotkey::NotAssigned,
        },
    };
    let res = catalog
        .apply(
            &full_plan,
            InputMethodReadOptions::default(),
            None,
            None::<fn(&InputMethodSnapshot, &InputMethodPlan) -> anyhow::Result<()>>,
            None::<fn() -> anyhow::Result<()>>,
        )
        .unwrap();
    assert_eq!(*platform.enabled_calls.borrow(), vec![MS_PINYIN.to_owned()]);
    assert_eq!(*platform.disabled_calls.borrow(), vec![EN_US.to_owned()]);
    assert_eq!(
        platform.order_calls.borrow().last().unwrap(),
        &vec![ZH_CN_KB.to_owned(), MS_PINYIN.to_owned()]
    );
    assert_eq!(res.snapshot.enabled.len(), 2);
}

#[test]
fn rollback_continues_after_independent_restore_step_fails() {
    let platform = FakePlatform::new(InputMethodSnapshot {
        enabled: vec![sample_snapshot().enabled[1].clone()],
        available: vec![sample_snapshot().enabled[0].clone()],
        default_tip_string: Some(EN_US.to_owned()),
        ..sample_snapshot()
    });
    let catalog = InputMethodCatalog::new(&platform);
    let desired = InputMethodPlan {
        enabled_tip_strings: vec![ZH_CN_KB.to_owned()],
        default_tip_string: ZH_CN_KB.to_owned(),
        hotkeys: SwitchHotkeys::WINDOWS_DEFAULT,
    };
    let err = catalog
        .apply(
            &desired,
            InputMethodReadOptions::default(),
            None,
            None::<fn(&InputMethodSnapshot, &InputMethodPlan) -> anyhow::Result<()>>,
            Some(|| {
                *platform.fail_disable.borrow_mut() = Some("profile locked".to_owned());
                anyhow::bail!("settings denied");
            }),
        )
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("profile locked"), "got: {msg}");
    assert_eq!(
        platform.snapshot.borrow().default_tip_string.as_deref(),
        Some(EN_US)
    );
    assert_eq!(*platform.notifications.borrow(), 2);
}

#[test]
fn mapping_write_failure_restores_membership_and_default() {
    let platform = FakePlatform::new(InputMethodSnapshot {
        enabled: vec![sample_snapshot().enabled[1].clone()],
        available: vec![sample_snapshot().enabled[0].clone()],
        default_tip_string: Some(EN_US.to_owned()),
        ..sample_snapshot()
    });
    let catalog = InputMethodCatalog::new(&platform);
    let desired = InputMethodPlan {
        enabled_tip_strings: vec![ZH_CN_KB.to_owned()],
        default_tip_string: ZH_CN_KB.to_owned(),
        hotkeys: SwitchHotkeys::WINDOWS_DEFAULT,
    };
    let err = catalog
        .apply(
            &desired,
            InputMethodReadOptions::default(),
            None,
            None::<fn(&InputMethodSnapshot, &InputMethodPlan) -> anyhow::Result<()>>,
            Some(|| anyhow::bail!("denied")),
        )
        .unwrap_err();
    assert!(err.to_string().contains("已尝试恢复原列表"));
    let snap = platform.snapshot.borrow();
    assert_eq!(snap.enabled.len(), 1);
    assert_eq!(snap.enabled[0].tip_string, EN_US);
    assert_eq!(snap.default_tip_string.as_deref(), Some(EN_US));
}

#[test]
fn stale_editor_cannot_remove_externally_added_layout() {
    let platform = FakePlatform::new(sample_snapshot());
    let catalog = InputMethodCatalog::new(&platform);
    let baseline = InputMethodPlanner::from_snapshot(
        &catalog.read(InputMethodReadOptions::default()).unwrap(),
    )
    .unwrap();
    platform.enable(MS_PINYIN).unwrap();

    let err = catalog
        .apply(
            &baseline,
            InputMethodReadOptions::default(),
            Some(&baseline),
            None::<fn(&InputMethodSnapshot, &InputMethodPlan) -> anyhow::Result<()>>,
            None::<fn() -> anyhow::Result<()>>,
        )
        .unwrap_err();
    assert!(err.to_string().contains("已更改"));
    assert!(
        platform
            .snapshot
            .borrow()
            .enabled
            .iter()
            .any(|i| i.tip_string.eq_ignore_ascii_case(MS_PINYIN))
    );
}

#[test]
fn enabled_order_ignores_preload_placeholders_and_managed_scope_persists() {
    let sogou = "0804:{86598FB9-66A2-463E-B9C2-AEB906D477AD}{607FDF85-FCC8-4DBD-A365-41296F980C9C}";
    let merged = merge_enabled_order([sogou], [ZH_CN_KB, EN_US]);
    assert_eq!(merged, vec![sogou, EN_US]);

    let catalog: HashSet<String> = [sogou, ZH_CN_KB, EN_US]
        .into_iter()
        .map(str::to_ascii_uppercase)
        .collect();
    let managed = merge_managed_tip_strings([sogou, ZH_CN_KB, EN_US], [], [sogou], &catalog);
    assert_eq!(managed, vec![sogou, ZH_CN_KB, EN_US]);

    assert!(is_non_keyboard_service("Microsoft 语音识别"));
    assert!(is_non_keyboard_service("触摸输入面板"));
    assert!(!is_non_keyboard_service("微软拼音"));
    assert_eq!(parse_hotkey(Some("4"), SwitchHotkey::LeftAltShift), SwitchHotkey::GraveAccent);
    assert_eq!(parse_hotkey(Some("99"), SwitchHotkey::CtrlShift), SwitchHotkey::CtrlShift);

    let langs: HashSet<u16> = [0x0804].into_iter().collect();
    let uncommon_kb = InputMethodInfo {
        tip_string: "0429:00000429".to_owned(),
        language_id: 0x0429,
        language_name: "波斯语".to_owned(),
        display_name: "波斯语".to_owned(),
        kind: TipKind::KeyboardLayout,
        is_enabled: false,
        is_default: false,
        processor_clsid: Guid::EMPTY,
        profile_guid: Guid::EMPTY,
        keyboard_layout_id: 0x0000_0429,
    };
    assert!(!should_offer(&uncommon_kb, &langs, false));
    assert!(should_offer(&uncommon_kb, &langs, true));
}

#[test]
fn conflict_detection_reports_duplicate_hotkey_and_unregistered_win_space() {
    let mut snap = sample_snapshot();
    snap.hotkeys = SwitchHotkeys {
        language_hotkey: SwitchHotkey::CtrlShift,
        layout_hotkey: SwitchHotkey::CtrlShift,
    };
    snap.win_space_maps_to_shift = true;
    let conflicts = InputMethodPlanner::detect_conflicts(&snap, Some(false));
    assert!(conflicts
        .iter()
        .any(|c| c.kind == InputMethodConflictKind::HotkeyDuplicate));
    assert!(conflicts
        .iter()
        .any(|c| c.kind == InputMethodConflictKind::WinSpaceTaskNotInstalled));

    snap.hotkeys = SwitchHotkeys {
        language_hotkey: SwitchHotkey::NotAssigned,
        layout_hotkey: SwitchHotkey::NotAssigned,
    };
    let conflicts = InputMethodPlanner::detect_conflicts(&snap, Some(true));
    assert!(conflicts.is_empty());
}

#[test]
fn runtime_commands_enforce_validation_backup_and_win_space_guard() {
    let dir = TempDir(temp_root("runtime"));
    let platform = FakePlatform::new(sample_snapshot());

    // health rejects args
    let bad_health =
        execute_with_platform(&dir.0, COMMAND_HEALTH, json!({"extra": true}), &platform, false)
            .unwrap_err();
    assert_eq!(
        bad_health.downcast_ref::<RuntimeError>().unwrap().code,
        "validation.failed"
    );

    let health = execute_with_platform(&dir.0, COMMAND_HEALTH, json!({}), &platform, false).unwrap();
    assert_eq!(health["toolId"], "ime-manager");
    assert_eq!(health["state"], "ready");

    // unknown command rejected
    let unknown =
        execute_with_platform(&dir.0, "ime-manager.unknown", json!({}), &platform, false)
            .unwrap_err();
    assert_eq!(
        unknown.downcast_ref::<RuntimeError>().unwrap().code,
        "command.not-found"
    );

    // snapshot returns legacy shape + conflicts + winSpaceTask
    let snap = execute_with_platform(
        &dir.0,
        COMMAND_SNAPSHOT,
        json!({"includeAllKeyboardLayouts": true}),
        &platform,
        false,
    )
    .unwrap();
    assert_eq!(snap["snapshot"]["platform"], "windows");
    assert_eq!(snap["snapshot"]["winSpaceMapsToShift"], false);
    assert!(snap["winSpaceTask"]["installed"].is_boolean());
    assert_eq!(snap["snapshot"]["enabled"][0]["kindLabel"], "键盘布局");

    // apply with winSpaceMapsToShift writes backup and config
    let apply = execute_with_platform(
        &dir.0,
        COMMAND_APPLY,
        json!({
            "expectedPlan": {
                "enabledTipStrings": [ZH_CN_KB, EN_US],
                "defaultTipString": ZH_CN_KB,
                "hotkeys": {
                    "languageHotkey": "left-alt-shift",
                    "layoutHotkey": "ctrl-shift"
                }
            },
            "expectedWinSpaceMapsToShift": false,
            "enabledTipStrings": [ZH_CN_KB, MS_PINYIN],
            "defaultTipString": MS_PINYIN,
            "languageHotkey": "ctrl-shift",
            "layoutHotkey": "not-assigned",
            "winSpaceMapsToShift": true,
            "includeAllKeyboardLayouts": false
        }),
        &platform,
        false,
    )
    .unwrap();
    assert_eq!(apply["snapshot"]["winSpaceMapsToShift"], true);
    assert_eq!(apply["diff"]["hasChanges"], true);
    assert_eq!(apply["diff"]["added"][0], MS_PINYIN);
    assert_eq!(apply["diff"]["removed"][0], EN_US);
    assert!(apply["backupPath"].as_str().is_some());
    assert_eq!(store::read_win_space_maps_to_shift(&dir.0), Some(true));
    let backup = store::read_latest_backup(&dir.0).unwrap();
    assert_eq!(backup.plan.enabled_tip_strings, vec![ZH_CN_KB, EN_US]);
    assert!(!backup.win_space_maps_to_shift);

    // stale expectedWinSpaceMapsToShift rejected
    let stale_ws = execute_with_platform(
        &dir.0,
        COMMAND_APPLY,
        json!({
            "expectedWinSpaceMapsToShift": false,
            "enabledTipStrings": [ZH_CN_KB, MS_PINYIN],
            "defaultTipString": MS_PINYIN,
            "languageHotkey": "ctrl-shift",
            "layoutHotkey": "not-assigned",
            "winSpaceMapsToShift": false
        }),
        &platform,
        false,
    )
    .unwrap_err();
    assert_eq!(
        stale_ws.downcast_ref::<RuntimeError>().unwrap().code,
        "plan.rejected"
    );
    assert!(stale_ws.to_string().contains("Win+Space"));

    // integer hotkey rejected
    let bad_hotkey = execute_with_platform(
        &dir.0,
        COMMAND_APPLY,
        json!({
            "enabledTipStrings": [ZH_CN_KB],
            "defaultTipString": ZH_CN_KB,
            "languageHotkey": 1,
            "layoutHotkey": "ctrl-shift"
        }),
        &platform,
        false,
    )
    .unwrap_err();
    assert_eq!(
        bad_hotkey.downcast_ref::<RuntimeError>().unwrap().code,
        "validation.failed"
    );

    // Win+Space-only change writes backup and persists toggle.
    let ws_only = execute_with_platform(
        &dir.0,
        COMMAND_APPLY,
        json!({
            "expectedWinSpaceMapsToShift": true,
            "enabledTipStrings": [ZH_CN_KB, MS_PINYIN],
            "defaultTipString": MS_PINYIN,
            "languageHotkey": "ctrl-shift",
            "layoutHotkey": "not-assigned",
            "winSpaceMapsToShift": false
        }),
        &platform,
        false,
    )
    .unwrap();
    assert_eq!(ws_only["diff"]["hasChanges"], false);
    assert_eq!(ws_only["snapshot"]["winSpaceMapsToShift"], false);
    assert!(ws_only["backupPath"].as_str().is_some());
    assert_eq!(store::read_win_space_maps_to_shift(&dir.0), Some(false));
}

#[test]
fn hotkey_failure_rolls_back_previous_membership_and_hotkeys() {
    let platform = FakePlatform::new(sample_snapshot());
    *platform.fail_hotkeys.borrow_mut() = Some("toggle key locked".to_owned());
    let catalog = InputMethodCatalog::new(&platform);
    let desired = InputMethodPlan {
        enabled_tip_strings: vec![ZH_CN_KB.to_owned(), MS_PINYIN.to_owned()],
        default_tip_string: MS_PINYIN.to_owned(),
        hotkeys: SwitchHotkeys {
            language_hotkey: SwitchHotkey::GraveAccent,
            layout_hotkey: SwitchHotkey::NotAssigned,
        },
    };
    let err = catalog
        .apply(
            &desired,
            InputMethodReadOptions::default(),
            None,
            None::<fn(&InputMethodSnapshot, &InputMethodPlan) -> anyhow::Result<()>>,
            None::<fn() -> anyhow::Result<()>>,
        )
        .unwrap_err();
    assert!(err.to_string().contains("toggle key locked"));
    let snap = platform.snapshot.borrow();
    assert_eq!(snap.default_tip_string.as_deref(), Some(ZH_CN_KB));
    assert_eq!(snap.hotkeys, SwitchHotkeys::WINDOWS_DEFAULT);
    assert!(
        snap.enabled
            .iter()
            .any(|i| i.tip_string.eq_ignore_ascii_case(EN_US))
    );
}

#[test]
fn unsupported_platform_returns_explicit_unsupported() {
    let dir = TempDir(temp_root("unsupported"));
    let platform = UnsupportedPlatform;

    let health = execute_with_platform(&dir.0, COMMAND_HEALTH, json!({}), &platform, false).unwrap();
    assert_eq!(health["state"], "unsupported");

    let snap = execute_with_platform(&dir.0, COMMAND_SNAPSHOT, json!({}), &platform, false).unwrap();
    assert_eq!(snap["snapshot"]["platform"], "unsupported");

    let apply = execute_with_platform(
        &dir.0,
        COMMAND_APPLY,
        json!({
            "enabledTipStrings": [EN_US],
            "defaultTipString": EN_US,
            "languageHotkey": "left-alt-shift",
            "layoutHotkey": "ctrl-shift"
        }),
        &platform,
        false,
    )
    .unwrap_err();
    assert!(apply.to_string().contains("仅支持 Windows"));
}

#[test]
fn remap_xml_escaping_state_matching_and_timestamp_formatting() {
    let dir = TempDir(temp_root("remap"));
    let source = dir.0.join(remap::HOST_FILE_NAME);
    let protected = dir.0.join("protected").join(remap::HOST_FILE_NAME);
    std::fs::create_dir_all(protected.parent().unwrap()).unwrap();
    std::fs::write(&source, b"fake-host-image").unwrap();
    std::fs::write(&protected, b"fake-host-image").unwrap();

    let meta = std::fs::metadata(&source).unwrap();
    let ticks = remap::system_time_to_dotnet_ticks(meta.modified().unwrap());
    let state = remap::build_task_state(&protected, meta.len() as i64, ticks);
    store::write_task_state(&dir.0, &state).unwrap();

    assert!(remap::is_installed_for_source(&dir.0, &source, &protected));
    let json_text = std::fs::read_to_string(store::win_space_shift_task_path(&dir.0)).unwrap();
    assert!(json_text.contains("\"TaskName\""));
    assert!(json_text.contains("\"ProtectedHostPath\""));

    // Changing source image invalidates registration match.
    std::fs::write(&source, b"different-host-image-bytes").unwrap();
    assert!(!remap::is_installed_for_source(&dir.0, &source, &protected));

    let xml = remap::build_task_xml(
        "S-1-5-21-100",
        &dir.0.join("A&B").join(remap::HOST_FILE_NAME),
        &dir.0.join("data <root>"),
    );
    assert!(xml.contains("A&amp;B"));
    assert!(xml.contains("data &lt;root&gt;"));
    assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
    assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));

    let utf16 = remap::encode_utf16le_with_bom(&xml);
    assert_eq!(&utf16[..2], &[0xFF, 0xFE]);

    assert_eq!(format_unix_secs_rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
    assert_eq!(
        format_unix_secs_rfc3339(
            UNIX_EPOCH
                .checked_add(Duration::from_secs(951_782_400))
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
            123
        ),
        "2000-02-29T00:00:00.123Z"
    );
}

#[test]
fn store_persists_managed_tips_and_win_space_atomically() {
    let dir = TempDir(temp_root("store"));
    assert_eq!(store::read_win_space_maps_to_shift(&dir.0), Some(false));
    store::write_win_space_maps_to_shift(&dir.0, true).unwrap();
    assert_eq!(store::read_win_space_maps_to_shift(&dir.0), Some(true));

    // Corrupt config reports None instead of silently pretending false.
    std::fs::write(store::win_space_shift_config_path(&dir.0), b"{bad json").unwrap();
    assert_eq!(store::read_win_space_maps_to_shift(&dir.0), None);

    store::write_managed_tips(&dir.0, &[ZH_CN_KB.to_owned(), "invalid".to_owned(), EN_US.to_owned()])
        .unwrap();
    assert_eq!(store::read_managed_tips(&dir.0), vec![ZH_CN_KB, EN_US]);
}

// ---------------------------------------------------------------------------
// Rust host migration, broker contract, disabled action states, and rollback
// ---------------------------------------------------------------------------

use mpt_ime_manager::models::{RemapActionAuditEntry, RemapInstallState};
use mpt_ime_manager::remap::{
    ActionHostLayout, ActionPolicy, BrokerLaunchError, BrokerLaunchSpec, BrokerLauncher,
    UserIdentityProvider,
};
use mpt_ime_manager::runtime::{
    ActionExecutionContext, COMMAND_BACKUPS, COMMAND_REMAP_INSTALL, COMMAND_REMAP_MIGRATE,
    COMMAND_REMAP_STATUS, COMMAND_REMAP_UNINSTALL, COMMAND_ROLLBACK,
    execute_with_platform_and_actions,
};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

fn make_pe_bytes(subsystem: u16) -> Vec<u8> {
    let mut bytes = vec![0u8; 256];
    bytes[0] = b'M';
    bytes[1] = b'Z';
    let pe_offset: u32 = 0x40;
    bytes[0x3C..0x40].copy_from_slice(&pe_offset.to_le_bytes());
    let off = pe_offset as usize;
    bytes[off..off + 4].copy_from_slice(b"PE\0\0");
    let opt = off + 24;
    bytes[opt..opt + 2].copy_from_slice(&0x010Bu16.to_le_bytes()); // PE32
    bytes[opt + 68..opt + 70].copy_from_slice(&subsystem.to_le_bytes());
    bytes
}

fn make_gui_binary(path: &Path, tag: &[u8]) -> String {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut bytes = make_pe_bytes(remap::IMAGE_SUBSYSTEM_WINDOWS_GUI);
    bytes.extend_from_slice(tag);
    std::fs::write(path, &bytes).unwrap();
    remap::sha256_file(path).unwrap()
}

fn test_action_policy(stop_root: &Path) -> ActionPolicy {
    ActionPolicy {
        require_windows: false,
        require_gui_pe: true,
        require_trusted_location: false,
        require_user_identity: true,
        reparse_stop_root: Some(stop_root.to_path_buf()),
        request_timeout: Duration::from_secs(10),
    }
}

struct FakeIdentity {
    sid: String,
    fail_sid: bool,
    fail_owner: bool,
}

impl FakeIdentity {
    fn ok(sid: &str) -> Self {
        Self {
            sid: sid.to_owned(),
            fail_sid: false,
            fail_owner: false,
        }
    }
}

impl UserIdentityProvider for FakeIdentity {
    fn current_user_sid(&self) -> anyhow::Result<String> {
        if self.fail_sid {
            anyhow::bail!("token query denied");
        }
        Ok(self.sid.clone())
    }

    fn verify_file_owner(&self, _path: &Path, expected_sid: &str) -> anyhow::Result<()> {
        if self.fail_owner || expected_sid != self.sid {
            anyhow::bail!("owner mismatch");
        }
        Ok(())
    }
}

enum FakeBrokerMode {
    NormalInstallUninstall,
    ExitCode(i32),
    CorruptProtectedBinary,
    UacCancelled,
}

struct FakeBrokerLauncher {
    protected_host: PathBuf,
    mode: Mutex<FakeBrokerMode>,
    specs: Mutex<Vec<BrokerLaunchSpec>>,
}

impl FakeBrokerLauncher {
    fn new(protected_host: PathBuf, mode: FakeBrokerMode) -> Self {
        Self {
            protected_host,
            mode: Mutex::new(mode),
            specs: Mutex::new(Vec::new()),
        }
    }
}

impl BrokerLauncher for FakeBrokerLauncher {
    fn launch_elevated_gui(
        &self,
        spec: &BrokerLaunchSpec,
        cancel: Option<&AtomicBool>,
    ) -> Result<i32, BrokerLaunchError> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(BrokerLaunchError::Cancelled);
        }
        self.specs.lock().unwrap().push(spec.clone());
        let mode = self.mode.lock().unwrap();
        match &*mode {
            FakeBrokerMode::ExitCode(code) => return Ok(*code),
            FakeBrokerMode::UacCancelled => return Err(BrokerLaunchError::UacCancelled),
            FakeBrokerMode::CorruptProtectedBinary => {
                if let Some(parent) = self.protected_host.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(&self.protected_host, b"MZ-corrupted").unwrap();
                let data_root = arg_flag(&spec.args, "--data-root").unwrap();
                let state = remap::build_task_state(&self.protected_host, 12, 12345);
                store::write_task_state(Path::new(data_root), &state).unwrap();
                return Ok(0);
            }
            FakeBrokerMode::NormalInstallUninstall => {}
        }
        drop(mode);

        // Mirror desktop/apps/broker/src/cli.rs + task_installer.rs contract strictly.
        if spec.args.len() >= 2
            && spec.args[0] == "input-remap"
            && spec.args[1] == "install"
        {
            let data_root = Path::new(arg_flag(&spec.args, "--data-root").unwrap());
            let source = Path::new(arg_flag(&spec.args, "--source").unwrap());
            if !source
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(remap::HOST_FILE_NAME))
            {
                return Ok(2);
            }
            if let Some(parent) = self.protected_host.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::copy(source, &self.protected_host).unwrap();
            let meta = std::fs::metadata(source).unwrap();
            let ticks = remap::system_time_to_dotnet_ticks(meta.modified().unwrap());
            let state =
                remap::build_task_state(&self.protected_host, meta.len() as i64, ticks);
            store::write_task_state(data_root, &state).unwrap();
            Ok(0)
        } else if spec.args.len() >= 2
            && spec.args[0] == "input-remap"
            && spec.args[1] == "uninstall"
        {
            let data_root = Path::new(arg_flag(&spec.args, "--data-root").unwrap());
            let _ = std::fs::remove_file(&self.protected_host);
            store::remove_task_state(data_root);
            Ok(0)
        } else {
            Ok(2)
        }
    }
}

fn arg_flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let idx = args.iter().position(|a| a == name)?;
    args.get(idx + 1).map(String::as_str)
}

#[test]
fn sha256_pe_subsystem_and_quote_arg_match_fips_and_broker_parity() {
    assert_eq!(
        remap::sha256_bytes(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        remap::sha256_bytes(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        remap::sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );

    assert_eq!(
        remap::parse_pe_subsystem(&make_pe_bytes(2)),
        Some(remap::IMAGE_SUBSYSTEM_WINDOWS_GUI)
    );
    assert_eq!(remap::parse_pe_subsystem(&make_pe_bytes(3)), Some(3));
    assert_eq!(remap::parse_pe_subsystem(b"not-pe"), None);

    assert_eq!(remap::quote_arg(r"C:\data\"), r#""C:\data\\""#);
    assert_eq!(remap::quote_arg(r#"a "b""#), r#""a \"b\"""#);
    let xml = remap::build_task_xml(
        "S-1-5-21-1",
        Path::new(r"C:\Program Files\MPT\MyPowerTools.InputRemapHost.exe"),
        Path::new(r"C:\data\"),
    );
    assert!(xml.contains(r"&quot;C:\data\\&quot;"));

    assert!(remap::reject_device_or_ads_path(Path::new(r"\\?\C:\a.exe")).is_err());
    assert!(remap::reject_device_or_ads_path(Path::new(r"C:\a.exe:stream")).is_err());
    assert!(remap::reject_device_or_ads_path(Path::new(r"C:\a.exe")).is_ok());

    assert!(remap::fixed_hex_eq("AbCd", "aBcD"));
    assert!(!remap::fixed_hex_eq("AbCd", "AbCe"));
}

#[test]
fn host_discovery_prefers_rust_binaries_and_flags_legacy_dotnet_hosts() {
    let dir = TempDir(temp_root("discovery"));
    let install_root = dir.0.join("Install");
    let runner_exe = install_root.join("Runner").join("mpt-runner.exe");
    std::fs::create_dir_all(runner_exe.parent().unwrap()).unwrap();
    std::fs::write(&runner_exe, b"MZ").unwrap();

    // Only retired .NET hosts present -> remap/broker stay None, legacy flags set.
    let legacy_remap = install_root.join("InputRemap").join(remap::HOST_FILE_NAME);
    let legacy_broker = install_root
        .join("Broker")
        .join(remap::LEGACY_BROKER_FILE_NAME);
    make_gui_binary(&legacy_remap, b"legacy-dotnet-remap");
    make_gui_binary(&legacy_broker, b"legacy-dotnet-broker");
    let protected = dir.0.join("ProgramFiles").join(remap::HOST_FILE_NAME);

    let legacy_only =
        remap::discover_action_hosts(Some(&runner_exe), Some(&install_root), Some(&protected));
    assert!(legacy_only.remap_executable.is_none());
    assert!(legacy_only.broker_executable.is_none());
    assert!(legacy_only.legacy_remap_executable.is_some());
    assert!(legacy_only.legacy_broker_executable.is_some());
    assert!(remap::validate_source_path(&legacy_remap).is_err());

    let policy = test_action_policy(&dir.0);
    let status = remap::evaluate_action_status(&dir.0, &legacy_only, &policy);
    assert_eq!(status.state, RemapInstallState::LegacyRemapOnly);
    assert!(!status.install_action.enabled);
    assert_eq!(
        status.install_action.reason_code.as_deref(),
        Some("legacy-remap-only")
    );
    assert!(!status.migrate_action.enabled);
    assert!(!status.uninstall_action.enabled);
    assert!(!status.toggle_action.enabled);

    // Add Rust mpt-remap.exe with different bytes -> still flags legacy_remap_detected
    // and reports legacy-broker-only because mpt-broker.exe is still missing.
    let rust_remap = install_root
        .join("InputRemap")
        .join(remap::RUST_REMAP_FILE_NAME);
    let rust_sha = make_gui_binary(&rust_remap, b"rust-remap-v2");
    let mixed =
        remap::discover_action_hosts(Some(&runner_exe), Some(&install_root), Some(&protected));
    assert_eq!(mixed.remap_executable.as_deref(), Some(rust_remap.as_path()));
    assert!(mixed.legacy_remap_executable.is_some());
    let status = remap::evaluate_action_status(&dir.0, &mixed, &policy);
    assert_eq!(status.state, RemapInstallState::LegacyBrokerOnly);
    assert!(!status.install_action.enabled);
    assert_eq!(
        status.install_action.reason_code.as_deref(),
        Some("legacy-broker-only")
    );

    // When compat copy matches Rust mpt-remap.exe byte-for-byte, legacy_remap_detected is false.
    make_gui_binary(&legacy_remap, b"rust-remap-v2");
    let rust_broker = install_root
        .join("Broker")
        .join(remap::RUST_BROKER_FILE_NAME);
    make_gui_binary(&rust_broker, b"rust-broker-v2");
    let full =
        remap::discover_action_hosts(Some(&runner_exe), Some(&install_root), Some(&protected));
    assert!(full.legacy_remap_executable.is_none());
    let status = remap::evaluate_action_status(&dir.0, &full, &policy);
    assert_eq!(status.state, RemapInstallState::NotInstalled);
    assert!(status.install_action.enabled);
    assert!(!status.migrate_action.enabled);
    assert!(!status.uninstall_action.enabled);
    assert_eq!(status.current_remap_sha256.as_deref(), Some(rust_sha.as_str()));
}

#[test]
fn end_to_end_install_migration_failure_rollback_and_uninstall_via_fake_broker() {
    let dir = TempDir(temp_root("e2e-remap"));
    let data_root = dir.0.join("data");
    std::fs::create_dir_all(&data_root).unwrap();
    let rust_remap = dir.0.join("install").join(remap::RUST_REMAP_FILE_NAME);
    let rust_broker = dir.0.join("install").join(remap::RUST_BROKER_FILE_NAME);
    let protected = dir.0.join("protected").join(remap::HOST_FILE_NAME);

    let rust_sha = make_gui_binary(&rust_remap, b"rust-remap-image-v1");
    make_gui_binary(&rust_broker, b"rust-broker-image-v1");

    // Seed a retired .NET protected installation to verify migration workflow.
    make_gui_binary(&protected, b"retired-dotnet-remap-image");
    let legacy_meta = std::fs::metadata(&protected).unwrap();
    let legacy_state = remap::build_task_state(
        &protected,
        legacy_meta.len() as i64,
        remap::system_time_to_dotnet_ticks(legacy_meta.modified().unwrap()),
    );
    store::write_task_state(&data_root, &legacy_state).unwrap();
    let orig_task_bytes = std::fs::read(store::win_space_shift_task_path(&data_root)).unwrap();

    let hosts = ActionHostLayout {
        remap_executable: Some(rust_remap.clone()),
        broker_executable: Some(rust_broker.clone()),
        legacy_remap_executable: None,
        legacy_broker_executable: None,
        protected_host_path: Some(protected.clone()),
    };
    let policy = test_action_policy(&dir.0);
    let identity = FakeIdentity::ok("S-1-5-21-100-200-300-1001");
    let launcher = FakeBrokerLauncher::new(protected.clone(), FakeBrokerMode::NormalInstallUninstall);
    let platform = FakePlatform::new(sample_snapshot());

    // 1. Read-only status detects migration-required and disables install/toggle.
    let ctx = ActionExecutionContext {
        hosts: &hosts,
        policy: &policy,
        launcher: &launcher,
        identity: &identity,
    };
    let status = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_STATUS,
        json!({}),
        &platform,
        false,
        Some(&ctx),
    )
    .unwrap();
    assert_eq!(status["remapActions"]["state"], "migration-required");
    assert_eq!(status["remapActions"]["migrationRequired"], true);
    assert_eq!(status["remapActions"]["installAction"]["enabled"], false);
    assert_eq!(status["remapActions"]["migrateAction"]["enabled"], true);
    assert_eq!(status["remapActions"]["uninstallAction"]["enabled"], true);
    assert_eq!(status["remapActions"]["toggleAction"]["enabled"], false);
    assert!(launcher.specs.lock().unwrap().is_empty());

    // 2. Missing explicit context in execute_with_platform refuses privileged actions.
    let no_ctx_err = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_MIGRATE,
        json!({ "confirmed": true }),
        &platform,
        false,
        None,
    )
    .unwrap_err();
    assert_eq!(
        no_ctx_err.downcast_ref::<RuntimeError>().unwrap().code,
        "permission.required"
    );

    // 3. Missing user confirmation rejected without invoking broker.
    let unconfirmed = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_MIGRATE,
        json!({ "confirmed": false }),
        &platform,
        false,
        Some(&ctx),
    )
    .unwrap_err();
    assert_eq!(
        unconfirmed.downcast_ref::<RuntimeError>().unwrap().code,
        "permission.required"
    );
    assert!(launcher.specs.lock().unwrap().is_empty());

    // 4. Stale expectedState rejected before invoking broker.
    let stale = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_MIGRATE,
        json!({
            "confirmed": true,
            "expectedState": "not-installed"
        }),
        &platform,
        false,
        Some(&ctx),
    )
    .unwrap_err();
    assert_eq!(
        stale.downcast_ref::<RuntimeError>().unwrap().code,
        "plan.rejected"
    );
    assert!(launcher.specs.lock().unwrap().is_empty());

    // 5. Failed broker exit (code 3) preserves original task state.
    *launcher.mode.lock().unwrap() = FakeBrokerMode::ExitCode(3);
    let fail_err = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_MIGRATE,
        json!({
            "confirmed": true,
            "expectedState": "migration-required",
            "reason": "migrate with secret=topsecret123"
        }),
        &platform,
        false,
        Some(&ctx),
    )
    .unwrap_err();
    assert!(fail_err.to_string().contains("exit 3"));
    assert_eq!(
        std::fs::read(store::win_space_shift_task_path(&data_root)).unwrap(),
        orig_task_bytes
    );

    // 6. Corrupted protected binary returned with exit 0 is rejected and rolled back.
    *launcher.mode.lock().unwrap() = FakeBrokerMode::CorruptProtectedBinary;
    let corrupt_err = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_MIGRATE,
        json!({ "confirmed": true }),
        &platform,
        false,
        Some(&ctx),
    )
    .unwrap_err();
    assert!(corrupt_err.to_string().contains("哈希"));
    assert_eq!(
        std::fs::read(store::win_space_shift_task_path(&data_root)).unwrap(),
        orig_task_bytes
    );

    // 7. UAC cancel rolls back state and logs uac-cancelled.
    *launcher.mode.lock().unwrap() = FakeBrokerMode::UacCancelled;
    let uac_err = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_MIGRATE,
        json!({ "confirmed": true }),
        &platform,
        false,
        Some(&ctx),
    )
    .unwrap_err();
    assert_eq!(
        uac_err.downcast_ref::<RuntimeError>().unwrap().code,
        "permission.required"
    );

    // 8. Successful migration copies staged Rust binary via mpt-broker.exe and records metadata.
    *launcher.mode.lock().unwrap() = FakeBrokerMode::NormalInstallUninstall;
    let migrated = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_MIGRATE,
        json!({
            "confirmed": true,
            "expectedState": "migration-required"
        }),
        &platform,
        false,
        Some(&ctx),
    )
    .unwrap();
    assert_eq!(migrated["action"], "input-remap.migrate");
    assert_eq!(migrated["remapActions"]["state"], "installed-rust");
    assert_eq!(migrated["remapActions"]["migrationRequired"], false);
    assert_eq!(migrated["remapActions"]["installAction"]["enabled"], false);
    assert_eq!(migrated["remapActions"]["migrateAction"]["enabled"], false);
    assert_eq!(migrated["remapActions"]["uninstallAction"]["enabled"], true);
    assert_eq!(migrated["remapActions"]["toggleAction"]["enabled"], true);
    assert_eq!(migrated["userSidVerified"], true);
    assert_eq!(remap::sha256_file(&protected).unwrap(), rust_sha);

    let last_spec = launcher.specs.lock().unwrap().last().unwrap().clone();
    assert_eq!(last_spec.args[0], "input-remap");
    assert_eq!(last_spec.args[1], "install");
    let staged_arg = Path::new(arg_flag(&last_spec.args, "--source").unwrap());
    assert!(
        staged_arg
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(remap::HOST_FILE_NAME))
    );
    assert_eq!(remap::sha256_file(staged_arg).unwrap(), rust_sha);

    let host_meta = store::read_remap_host_meta(&data_root).unwrap();
    assert_eq!(host_meta.source_file_name, remap::RUST_REMAP_FILE_NAME);
    assert_eq!(host_meta.broker_file_name, remap::RUST_BROKER_FILE_NAME);
    assert_eq!(host_meta.source_sha256, rust_sha);

    // 9. Updating mpt-remap.exe immediately triggers migration-required again.
    make_gui_binary(&rust_remap, b"rust-remap-image-v2");
    let updated_status = remap::evaluate_action_status(&data_root, &hosts, &policy);
    assert_eq!(updated_status.state, RemapInstallState::MigrationRequired);
    assert!(updated_status.migrate_action.enabled);

    // 10. Uninstall cleans task state, host metadata, and staged compat binary.
    let uninstalled = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_UNINSTALL,
        json!({ "confirmed": true }),
        &platform,
        false,
        Some(&ctx),
    )
    .unwrap();
    assert_eq!(uninstalled["remapActions"]["state"], "not-installed");
    assert!(store::read_task_state(&data_root).is_none());
    assert!(store::read_remap_host_meta(&data_root).is_none());
    assert!(!store::staging_dir(&data_root).join(remap::HOST_FILE_NAME).exists());

    // 11. Fresh install succeeds cleanly.
    let installed = execute_with_platform_and_actions(
        &data_root,
        COMMAND_REMAP_INSTALL,
        json!({ "confirmed": true }),
        &platform,
        false,
        Some(&ctx),
    )
    .unwrap();
    assert_eq!(installed["remapActions"]["state"], "installed-rust");

    // Audit log captured transitions including uac-cancelled and succeeded.
    let audit = store::read_action_audit(&data_root);
    assert!(audit.iter().any(|e| e.result == "uac-cancelled"));
    assert!(audit.iter().any(|e| e.result == "succeeded"));
}

#[test]
fn disabled_states_reject_console_pe_identity_failure_and_redact_audit() {
    let dir = TempDir(temp_root("disabled"));
    let data_root = dir.0.join("data");
    std::fs::create_dir_all(&data_root).unwrap();
    let rust_remap = dir.0.join(remap::RUST_REMAP_FILE_NAME);
    let rust_broker = dir.0.join(remap::RUST_BROKER_FILE_NAME);
    let protected = dir.0.join("protected").join(remap::HOST_FILE_NAME);

    make_gui_binary(&rust_remap, b"gui-remap");
    // Console subsystem (3) must be rejected before launch!
    std::fs::write(&rust_broker, make_pe_bytes(3)).unwrap();

    let hosts = ActionHostLayout {
        remap_executable: Some(rust_remap.clone()),
        broker_executable: Some(rust_broker.clone()),
        legacy_remap_executable: None,
        legacy_broker_executable: None,
        protected_host_path: Some(protected.clone()),
    };
    let policy = test_action_policy(&dir.0);
    let identity = FakeIdentity::ok("S-1-5-21-1-2-3-1001");
    let launcher = FakeBrokerLauncher::new(protected.clone(), FakeBrokerMode::NormalInstallUninstall);

    let status = remap::evaluate_action_status(&data_root, &hosts, &policy);
    assert_eq!(status.state, RemapInstallState::UntrustedHost);
    assert!(!status.broker_available);
    assert!(!status.install_action.enabled);
    assert_eq!(
        status.install_action.reason_code.as_deref(),
        Some("broker-untrusted")
    );

    // Fix broker PE to GUI, then verify user identity failure blocks launch.
    make_gui_binary(&rust_broker, b"gui-broker");
    let bad_identity = FakeIdentity {
        sid: "S-1-5-21-1-2-3-1001".to_owned(),
        fail_sid: true,
        fail_owner: false,
    };
    let err = remap::execute_remap_action(
        &remap::RemapActionRequest::Install {
            data_root: data_root.clone(),
            source_path: rust_remap,
            reason: "test password=hunter2 Authorization: Bearer supersecret token=abc123"
                .to_owned(),
        },
        &hosts,
        &policy,
        &launcher,
        &bad_identity,
        true,
        None,
    )
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<RuntimeError>().unwrap().code,
        "permission.required"
    );
    assert!(launcher.specs.lock().unwrap().is_empty());

    // Audit redaction strips secret values.
    store::append_action_audit(
        &data_root,
        &RemapActionAuditEntry {
            timestamp: "2026-12-26T00:00:00.000Z".to_owned(),
            action: "test".to_owned(),
            source_file_name: String::new(),
            broker_file_name: String::new(),
            result: "failed".to_owned(),
            detail: "password=hunter2 Authorization: Bearer supersecret token=abc123".to_owned(),
        },
    );
    let raw = std::fs::read_to_string(store::action_audit_path(&data_root)).unwrap();
    assert!(!raw.contains("hunter2"));
    assert!(!raw.contains("supersecret"));
    assert!(!raw.contains("abc123"));
    assert!(raw.contains("[REDACTED]"));

    let _ = identity;
}

#[test]
fn backup_listing_and_rollback_restore_previous_plan_and_reject_traversal() {
    let dir = TempDir(temp_root("rollback-cmd"));
    let platform = FakePlatform::new(sample_snapshot());

    // First apply switches to ZH_CN_KB + MS_PINYIN and enables Win+Space.
    let first = execute_with_platform(
        &dir.0,
        COMMAND_APPLY,
        json!({
            "enabledTipStrings": [ZH_CN_KB, MS_PINYIN],
            "defaultTipString": MS_PINYIN,
            "languageHotkey": "ctrl-shift",
            "layoutHotkey": "not-assigned",
            "winSpaceMapsToShift": true
        }),
        &platform,
        false,
    )
    .unwrap();
    let first_backup = first["backupPath"].as_str().unwrap().to_owned();

    // Second apply changes hotkeys and disables Win+Space.
    let _second = execute_with_platform(
        &dir.0,
        COMMAND_APPLY,
        json!({
            "enabledTipStrings": [EN_US],
            "defaultTipString": EN_US,
            "languageHotkey": "grave-accent",
            "layoutHotkey": "left-alt-shift",
            "winSpaceMapsToShift": false
        }),
        &platform,
        false,
    )
    .unwrap();

    let listed = execute_with_platform(&dir.0, COMMAND_BACKUPS, json!({ "limit": 10 }), &platform, false)
        .unwrap();
    let backups = listed["backups"].as_array().unwrap();
    assert_eq!(backups.len(), 2);

    // Path traversal and absolute paths rejected.
    for bad in [
        "../win-space-shift.json",
        "state/tools/ime-manager/backups/../win-space-shift.json",
        "state/tools/ime-manager/backups/sub/a.json",
        "C:\\Windows\\System32\\config.json",
    ] {
        let err = execute_with_platform(
            &dir.0,
            COMMAND_ROLLBACK,
            json!({ "backupPath": bad }),
            &platform,
            false,
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<RuntimeError>().unwrap().code,
            "validation.failed"
        );
    }

    // Roll back to first backup (original snapshot: ZH_CN_KB + EN_US, defaults, winSpace=false).
    let rolled = execute_with_platform(
        &dir.0,
        COMMAND_ROLLBACK,
        json!({ "backupPath": first_backup, "restoreWinSpace": true }),
        &platform,
        false,
    )
    .unwrap();
    assert_eq!(rolled["restoredFrom"], first_backup);
    assert_eq!(rolled["snapshot"]["defaultTipString"], ZH_CN_KB);
    assert_eq!(rolled["snapshot"]["winSpaceMapsToShift"], false);
    assert_eq!(
        rolled["snapshot"]["hotkeys"]["languageHotkey"],
        "left-alt-shift"
    );
    assert_eq!(store::read_win_space_maps_to_shift(&dir.0), Some(false));
    assert!(rolled["backupPath"].as_str().is_some());
}
