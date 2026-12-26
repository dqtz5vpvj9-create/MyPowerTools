#![cfg(feature = "ui")]

use cpui::{App, Context, Offscreen, Theme, Ui};
use mpt_ime_manager::ui::Page;
use serde_json::{Value, json};

struct Host {
    page: Page,
    envelope: Value,
    emitted: Vec<(String, Value)>,
}

impl App for Host {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some(cmd) = self.page.show(ui, &self.envelope) {
            self.emitted.push(cmd);
        }
    }
}

fn base_snapshot() -> Value {
    json!({
        "platform": "windows",
        "enabled": [
            {
                "tipString": "0804:00000804",
                "languageId": 2052,
                "languageName": "中文(简体)",
                "displayName": "中文(简体) - 美式键盘",
                "kind": "keyboard-layout",
                "kindLabel": "键盘布局",
                "isEnabled": true,
                "isDefault": true,
                "processorClsid": "00000000-0000-0000-0000-000000000000",
                "profileGuid": "00000000-0000-0000-0000-000000000000",
                "keyboardLayoutId": 2052
            },
            {
                "tipString": "0409:00000409",
                "languageId": 1033,
                "languageName": "英语(美国)",
                "displayName": "美式键盘",
                "kind": "keyboard-layout",
                "kindLabel": "键盘布局",
                "isEnabled": true,
                "isDefault": false,
                "processorClsid": "00000000-0000-0000-0000-000000000000",
                "profileGuid": "00000000-0000-0000-0000-000000000000",
                "keyboardLayoutId": 1033
            }
        ],
        "available": [],
        "defaultTipString": "0804:00000804",
        "hotkeys": {
            "languageHotkey": "left-alt-shift",
            "layoutHotkey": "ctrl-shift"
        },
        "winSpaceMapsToShift": false
    })
}

fn render_envelope(envelope: Value) -> Vec<u32> {
    let mut target = Offscreen::new(960.0, 760.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(Theme::dark());
    let mut host = Host {
        page: Page::default(),
        envelope,
        emitted: Vec::new(),
    };
    ctx.frame(&mut target, &mut host);
    let snap = target.snapshot();
    assert_eq!((snap.width, snap.height), (960, 760));
    assert_eq!(snap.pixels.len(), 960 * 760);
    // Page must never auto-emit a mutating command while rendering a loaded snapshot.
    assert!(host.emitted.is_empty());
    snap.pixels.clone()
}

#[test]
fn offscreen_initial_empty_emits_only_read_only_snapshot_query() {
    let mut target = Offscreen::new(960.0, 760.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(Theme::dark());
    let mut host = Host {
        page: Page::default(),
        envelope: json!({}),
        emitted: Vec::new(),
    };
    ctx.frame(&mut target, &mut host);
    assert_eq!(host.emitted.len(), 1);
    assert_eq!(host.emitted[0].0, "ime-manager.snapshot");
}

#[test]
fn offscreen_renders_migration_disabled_and_verified_rust_states_distinctly() {
    let migration = render_envelope(json!({
        "snapshot": base_snapshot(),
        "conflicts": [],
        "winSpaceTask": {
            "taskName": "\\MyPowerTools WinSpace Shift",
            "installed": true,
            "statePresent": true,
            "protectedHostPath": "C:\\Program Files\\MyPowerTools\\InputRemap\\MyPowerTools.InputRemapHost.exe"
        },
        "remapActions": {
            "state": "migration-required",
            "taskName": "\\MyPowerTools WinSpace Shift",
            "installed": true,
            "migrationRequired": true,
            "statePresent": true,
            "remapAvailable": true,
            "brokerAvailable": true,
            "legacyRemapDetected": true,
            "legacyBrokerDetected": false,
            "remapExecutable": "C:\\Users\\test\\AppData\\Local\\Programs\\MyPowerTools\\InputRemap\\mpt-remap.exe",
            "brokerExecutable": "C:\\Users\\test\\AppData\\Local\\Programs\\MyPowerTools\\Broker\\mpt-broker.exe",
            "protectedHostPath": "C:\\Program Files\\MyPowerTools\\InputRemap\\MyPowerTools.InputRemapHost.exe",
            "installAction": { "enabled": false, "reasonCode": "migration-required", "reason": "请使用迁移到 Rust。" },
            "migrateAction": { "enabled": true },
            "uninstallAction": { "enabled": true },
            "toggleAction": { "enabled": false, "reasonCode": "migration-required", "reason": "需先迁移到 Rust mpt-remap.exe。" },
            "verifyAction": { "enabled": true },
            "summary": "检测到受保护任务仍为旧版 .NET 宿主，需要迁移到 Rust mpt-remap.exe。"
        }
    }));

    let disabled_broker = render_envelope(json!({
        "snapshot": base_snapshot(),
        "conflicts": [],
        "winSpaceTask": {
            "taskName": "\\MyPowerTools WinSpace Shift",
            "installed": false,
            "statePresent": false
        },
        "remapActions": {
            "state": "legacy-broker-only",
            "taskName": "\\MyPowerTools WinSpace Shift",
            "installed": false,
            "migrationRequired": false,
            "statePresent": false,
            "remapAvailable": true,
            "brokerAvailable": false,
            "legacyRemapDetected": false,
            "legacyBrokerDetected": true,
            "remapExecutable": "C:\\Users\\test\\AppData\\Local\\Programs\\MyPowerTools\\InputRemap\\mpt-remap.exe",
            "installAction": { "enabled": false, "reasonCode": "legacy-broker-only", "reason": "仅检测到旧版 .NET Broker，已禁用特权操作。" },
            "migrateAction": { "enabled": false, "reasonCode": "not-installed", "reason": "尚未注册受保护任务。" },
            "uninstallAction": { "enabled": false, "reasonCode": "not-installed", "reason": "尚未注册受保护任务。" },
            "toggleAction": { "enabled": false, "reasonCode": "legacy-broker-only", "reason": "缺少 Rust mpt-broker.exe。" },
            "verifyAction": { "enabled": true },
            "summary": "仅检测到已退役的旧版 .NET Broker，缺少 Rust mpt-broker.exe，已禁用特权任务操作。"
        }
    }));

    let verified_rust = render_envelope(json!({
        "snapshot": base_snapshot(),
        "conflicts": [],
        "winSpaceTask": {
            "taskName": "\\MyPowerTools WinSpace Shift",
            "installed": true,
            "statePresent": true,
            "protectedHostPath": "C:\\Program Files\\MyPowerTools\\InputRemap\\MyPowerTools.InputRemapHost.exe"
        },
        "remapActions": {
            "state": "installed-rust",
            "taskName": "\\MyPowerTools WinSpace Shift",
            "installed": true,
            "migrationRequired": false,
            "statePresent": true,
            "remapAvailable": true,
            "brokerAvailable": true,
            "legacyRemapDetected": false,
            "legacyBrokerDetected": false,
            "remapExecutable": "C:\\Users\\test\\AppData\\Local\\Programs\\MyPowerTools\\InputRemap\\mpt-remap.exe",
            "brokerExecutable": "C:\\Users\\test\\AppData\\Local\\Programs\\MyPowerTools\\Broker\\mpt-broker.exe",
            "protectedHostPath": "C:\\Program Files\\MyPowerTools\\InputRemap\\MyPowerTools.InputRemapHost.exe",
            "installAction": { "enabled": false, "reasonCode": "already-installed", "reason": "已注册。" },
            "migrateAction": { "enabled": false, "reasonCode": "up-to-date", "reason": "已是最新。" },
            "uninstallAction": { "enabled": true },
            "toggleAction": { "enabled": true },
            "verifyAction": { "enabled": true },
            "summary": "已通过 mpt-broker.exe 注册并验证 Rust mpt-remap.exe。"
        }
    }));

    let first = migration[0];
    assert!(migration.iter().any(|&p| p != first), "migration frame is blank");
    assert_ne!(migration, disabled_broker, "migration and disabled states must differ visually");
    assert_ne!(migration, verified_rust, "migration and verified Rust states must differ visually");
    assert_ne!(disabled_broker, verified_rust, "disabled and verified Rust states must differ visually");
}
