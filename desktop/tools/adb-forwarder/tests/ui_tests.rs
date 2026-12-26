//! Deterministic headless UI tests for `mpt_adb_forwarder::ui::Page` (UI-only feature).

use cpui::{App, Context, Offscreen, Theme, Ui};
use mpt_adb_forwarder::ui::Page;
use serde_json::{Value, json};

struct Harness {
    page: Page,
    snapshot: Value,
    emitted: Vec<(String, Value)>,
}

impl App for Harness {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some(cmd) = self.page.show(ui, &self.snapshot) {
            self.emitted.push(cmd);
        }
    }
}

#[test]
fn empty_snapshot_emits_single_safe_initial_state_query() {
    let mut target = Offscreen::new(1100.0, 720.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(Theme::light().compact());
    let mut app = Harness {
        page: Page::default(),
        snapshot: json!({}),
        emitted: Vec::new(),
    };
    let _ = ctx.frame(&mut target, &mut app);
    let _ = ctx.frame(&mut target, &mut app);
    assert_eq!(app.emitted.len(), 1);
    assert_eq!(app.emitted[0].0, "state");
    assert_eq!(app.emitted[0].1, json!({}));
}

#[test]
fn all_three_routes_render_without_panicking() {
    let mut target = Offscreen::new(1100.0, 720.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(Theme::dark().compact());
    let mut app = Harness {
        page: Page::default(),
        snapshot: json!({
            "_route": "forward",
            "_command": "refresh",
            "_busy": false,
            "ok": true,
            "settingsRevision": 2,
            "settings": { "adbPath": "adb", "applyMode": "brokered", "mappings": [] },
            "configPath": "D:/tmp/devices.ini",
            "configError": "",
            "config": {
                "forwardDevices": [{ "deviceId": "USB123", "port": 15555 }],
                "wakeupPadDeviceId": "",
                "wifiDevices": [{
                    "name": "Pixel7",
                    "enabled": true,
                    "usbSerial": "USB123",
                    "host": "10.33.0.243",
                    "port": 5555,
                    "intervalSeconds": 60
                }]
            },
            "state": {
                "health": "active",
                "summary": "1/1 台有线设备在线，1/1 台无线设备可连接",
                "adbPath": "adb",
                "configurationPath": "D:/tmp/devices.ini",
                "wakeupPadDeviceId": "",
                "forwardDevices": [{
                    "deviceId": "USB123",
                    "publicPort": 15555,
                    "internalPort": 30555,
                    "status": "online",
                    "authorized": true,
                    "lastSeenOnline": "2026-12-26T04:00:00.000Z",
                    "portProxyReady": true,
                    "adbForwardReady": true,
                    "lastAction": "USB 5555 → 本机 30555 已保持"
                }],
                "wifiDevices": [{
                    "name": "Pixel7",
                    "enabled": true,
                    "usbSerial": "USB123",
                    "host": "10.33.0.243",
                    "port": 5555,
                    "intervalSeconds": 60,
                    "status": "reachable",
                    "lastAction": "网络 ADB 可连接"
                }],
                "portProxyRules": [{
                    "listenAddress": "0.0.0.0",
                    "listenPort": 15555,
                    "connectAddress": "127.0.0.1",
                    "connectPort": 30555
                }],
                "adbForwardRules": [{ "serial": "USB123", "local": "tcp:30555", "remote": "tcp:5555" }],
                "adbReverseRules": [],
                "recentActivity": ["2026-12-26T04:00:00.000Z [info] ready"],
                "deviceDetails": [{
                    "id": "USB123",
                    "state": "device",
                    "authorized": true,
                    "model": "Pixel 6",
                    "product": "oriole",
                    "transportId": "1",
                    "connectionType": "usb"
                }]
            },
            "pendingBrokerRequests": [{
                "token": "0123456789abcdef0123456789abcdef",
                "action": "Ensure",
                "scope": "0.0.0.0:15555->127.0.0.1:30555",
                "expiresAt": "2026-12-26T04:05:00.000Z",
                "expired": false
            }],
            "events": [{
                "seq": 1,
                "timestamp": "2026-12-26T04:00:00.000Z",
                "eventType": "device.connected",
                "payload": { "message": "1 ADB device(s) detected." }
            }]
        }),
        emitted: Vec::new(),
    };

    for route in ["forward", "settings", "diagnostics"] {
        app.snapshot["_route"] = json!(route);
        let out = ctx.frame(&mut target, &mut app);
        assert!(out.drawn, "route {route} should draw");
    }
    assert!(app.emitted.is_empty(), "non-empty snapshot must not auto-emit writes");
}

#[test]
fn observability_alerts_invalid_broker_request_and_active_workflow_render_cleanly() {
    let mut target = Offscreen::new(1100.0, 720.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(Theme::light().compact());
    let mut app = Harness {
        page: Page::default(),
        snapshot: json!({
            "_route": "diagnostics",
            "_busy": false,
            "ok": true,
            "settingsRevision": 5,
            "settingsError": "settings.json 解析失败",
            "configError": "设备配置存在重复端口",
            "configPath": "D:/tmp/devices.ini",
            "workflowActive": true,
            "brokerAvailable": false,
            "brokerMessage": "管理员组件尚未安装。",
            "brokerAvailability": {
                "available": false,
                "message": "管理员组件尚未安装。",
                "executableName": null,
                "sha256": null
            },
            "logStats": {
                "bytes": 4096,
                "rotatedFiles": 2,
                "rotationCount": 3,
                "lastError": ""
            },
            "settings": {
                "adbPath": "adb",
                "applyMode": "brokered",
                "mappings": [{
                    "id": "custom",
                    "name": "Custom",
                    "enabled": true,
                    "listenAddress": "127.0.0.1",
                    "listenPort": 18080,
                    "connectAddress": "127.0.0.1",
                    "connectPort": 28080
                }]
            },
            "state": {
                "health": "degraded",
                "summary": "需要处理",
                "refreshCount": 12,
                "lastRefreshDurationMs": 42,
                "lastError": "adb missing"
            },
            "pendingBrokerRequests": [
                {
                    "token": "0123456789abcdef0123456789abcdef",
                    "digest": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "action": "Ensure",
                    "scope": "0.0.0.0:15555->127.0.0.1:30555",
                    "expiresAt": "2026-12-26T04:05:00.000Z",
                    "expired": false,
                    "validForBroker": true
                },
                {
                    "token": "fedcba9876543210fedcba9876543210",
                    "digest": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "action": "Ensure",
                    "scope": "legacy",
                    "expiresAt": "2026-12-26T04:05:00.000Z",
                    "expired": false,
                    "validForBroker": false
                }
            ]
        }),
        emitted: Vec::new(),
    };

    for route in ["forward", "settings", "diagnostics"] {
        app.snapshot["_route"] = json!(route);
        let out = ctx.frame(&mut target, &mut app);
        assert!(out.drawn, "route {route} should draw");
    }
    assert!(app.emitted.is_empty());
}
