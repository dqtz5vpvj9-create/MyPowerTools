//! Wire-format and JSON-argument parity tests for legacy .NET ServiceManager
//! (`mypowertools.servicemanager.v1`) and HostControl (`mypowertools.hostcontrol.v1`)
//! desktop requests, using static protobuf byte fixtures and generated `mpt_protocol` APIs.

use mpt_protocol::auth::{
    CALLER_TOOL_HEADER, DATA_ROOT_ENV, HOST_CONTROL_AUTH_HEADER, HOST_CONTROL_TOKEN_REL_PATH,
    SERVICE_MANAGER_AUTH_HEADER, SERVICE_MANAGER_ENDPOINT_ENV, SERVICE_MANAGER_TOKEN_REL_PATH,
};
use mpt_protocol::host::quick_action::Target as QuickActionTarget;
use mpt_protocol::host::{
    CancelCommandRequest, CommandExecutionResponse, CommandTarget, DashboardSnapshotRequest,
    ExecuteCommandRequest, GetModuleDetailRequest, GetSettingsRequest, GetSettingsSchemaRequest,
    GetToolRequest, HistoryBufferStats, HostEventsRequest, InstallPackageRequest,
    ListBrokerAuditRequest, ListCommandsRequest, ListModulesRequest, ListNotificationsRequest,
    ListPackagesRequest, ListToolsRequest, NavigationTarget, NotificationItem,
    NotificationReadFilter, OpenShellRequest, PackageOperationRequest, PingRequest, PingResponse,
    PublishToolEventRequest, QuickAction, QuitRunnerRequest, RestartRuntimeProcessRequest,
    RuntimeDiagnostics, SetModuleEnabledRequest, SetNotificationReadStateRequest,
    SetRuntimeProcessRestartPolicyRequest, SettingsSnapshot,
    TailLogsRequest as HostTailLogsRequest, UpdateSettingsRequest,
};
use mpt_protocol::ipc::{
    DEFAULT_RUNNER_PIPE_NAME, DEFAULT_RUNNER_SOCKET_NAME, DEFAULT_SERVICE_MANAGER_PIPE_NAME,
    DEFAULT_SERVICE_MANAGER_SOCKET_NAME,
};
use mpt_protocol::service::{
    GetUnitRequest, ListUnitsRequest, LogEntry as ServiceLogEntry, ReloadRequest, ShutdownRequest,
    SubscribeUnitEventsRequest, TailLogsRequest as ServiceTailLogsRequest, UnitEvent,
    UnitOpRequest, UnitReadiness, UnitSnapshot, UnitState,
};
use mpt_protocol::{
    HOST_CONTROL_PROTOCOL_VERSION, HOST_VERSION, MODULE_PROTOCOL_VERSION, json_to_struct,
    struct_to_json, value_to_json,
};
use prost::Message;
use prost_types::{Duration, NullValue, Struct, Timestamp, Value, value::Kind};
use serde_json::{Value as JsonValue, json};

/// Unix seconds `1_700_000_000` (`0x6553_f100`) encoded as unsigned protobuf varint.
const TS_1700000000: &[u8] = &[0x80, 0xe2, 0xcf, 0xaa, 0x06];
/// `google.protobuf.Timestamp { seconds: 1_700_000_000, nanos: 0 }` message body (6 bytes).
const TS_MSG_1700000000: &[u8] = &[0x08, 0x80, 0xe2, 0xcf, 0xaa, 0x06];

fn assert_wire_roundtrip<M>(msg: &M, expected: &[u8])
where
    M: Message + Default + PartialEq + std::fmt::Debug,
{
    assert_eq!(msg.encode_to_vec().as_slice(), expected);
    assert_eq!(&M::decode(expected).unwrap(), msg);
}

#[test]
fn legacy_endpoint_header_and_version_constants_match_dotnet() {
    assert_eq!(HOST_VERSION, "0.2.0");
    assert_eq!(HOST_CONTROL_PROTOCOL_VERSION, "1.0");
    assert_eq!(MODULE_PROTOCOL_VERSION, "1.0");

    assert_eq!(DEFAULT_RUNNER_PIPE_NAME, "mypowertools.runner.hostcontrol");
    assert_eq!(
        DEFAULT_RUNNER_SOCKET_NAME,
        "mypowertools.runner.hostcontrol.sock"
    );
    // Preserve the legacy "mypewertools" spelling used by existing .NET hosts.
    assert_eq!(
        DEFAULT_SERVICE_MANAGER_PIPE_NAME,
        "mypewertools.servicemanager.v1"
    );
    assert_eq!(
        DEFAULT_SERVICE_MANAGER_SOCKET_NAME,
        "mypewertools.servicemanager.v1.sock"
    );

    assert_eq!(HOST_CONTROL_AUTH_HEADER, "x-mpt-hostcontrol-token");
    assert_eq!(SERVICE_MANAGER_AUTH_HEADER, "x-mpt-servicemanager-token");
    assert_eq!(CALLER_TOOL_HEADER, "x-mpt-caller-tool");
    assert_eq!(DATA_ROOT_ENV, "MPT_DATA_ROOT");
    assert_eq!(SERVICE_MANAGER_ENDPOINT_ENV, "MPT_SERVICEMANAGER_ENDPOINT");
    assert_eq!(HOST_CONTROL_TOKEN_REL_PATH, "state/hostcontrol.token");
    assert_eq!(SERVICE_MANAGER_TOKEN_REL_PATH, "state/servicemanager.token");
}

#[test]
fn service_manager_request_and_enum_wire_tags_match_static_fixtures() {
    assert_eq!(UnitState::Unspecified as i32, 0);
    assert_eq!(UnitState::Inactive as i32, 1);
    assert_eq!(UnitState::Activating as i32, 2);
    assert_eq!(UnitState::Active as i32, 3);
    assert_eq!(UnitState::Degraded as i32, 4);
    assert_eq!(UnitState::Failed as i32, 5);
    assert_eq!(UnitState::Deactivating as i32, 6);

    assert_eq!(ReloadRequest::default().encode_to_vec(), b"");
    assert_eq!(ShutdownRequest::default().encode_to_vec(), b"");
    assert_eq!(ListUnitsRequest::default().encode_to_vec(), b"");

    let list_units_bytes: &[u8] = &[
        0x0a, 0x0a, b's', b'c', b'r', b'e', b'e', b'n', b'e', b'a', b's', b'e', // tool_id = 1
        0x10, 0x03, // state = 2 (ACTIVE)
    ];
    let list_units = ListUnitsRequest {
        tool_id: "screenease".to_owned(),
        state: UnitState::Active as i32,
    };
    assert_eq!(list_units.encode_to_vec(), list_units_bytes);
    assert_eq!(ListUnitsRequest::decode(list_units_bytes).unwrap(), list_units);

    let get_unit_bytes: &[u8] = &[
        0x0a, 0x12, b's', b'c', b'r', b'e', b'e', b'n', b'e', b'a', b's', b'e', b'.', b's', b'e',
        b'r', b'v', b'i', b'c', b'e', // unit_id = 1
    ];
    let get_unit = GetUnitRequest {
        unit_id: "screenease.service".to_owned(),
    };
    assert_eq!(get_unit.encode_to_vec(), get_unit_bytes);
    assert_eq!(GetUnitRequest::decode(get_unit_bytes).unwrap(), get_unit);

    let op_bytes: &[u8] = &[
        0x0a, 0x12, b's', b'c', b'r', b'e', b'e', b'n', b'e', b'a', b's', b'e', b'.', b's', b'e',
        b'r', b'v', b'i', b'c', b'e', // unit_id = 1
        0x12, 0x0a, b's', b'c', b'r', b'e', b'e', b'n', b'e', b'a', b's',
        b'e', // caller_tool_id = 2
    ];
    let op = UnitOpRequest {
        unit_id: "screenease.service".to_owned(),
        caller_tool_id: "screenease".to_owned(),
    };
    assert_eq!(op.encode_to_vec(), op_bytes);
    assert_eq!(UnitOpRequest::decode(op_bytes).unwrap(), op);

    let tail_logs_bytes: &[u8] = &[
        0x0a, 0x12, b's', b'c', b'r', b'e', b'e', b'n', b'e', b'a', b's', b'e', b'.', b's', b'e',
        b'r', b'v', b'i', b'c', b'e', // unit_id = 1
        0x10, 0xc8, 0x01, // tail_lines = 2 (200)
    ];
    let tail_logs = ServiceTailLogsRequest {
        unit_id: "screenease.service".to_owned(),
        tail_lines: 200,
    };
    assert_eq!(tail_logs.encode_to_vec(), tail_logs_bytes);
    assert_eq!(
        ServiceTailLogsRequest::decode(tail_logs_bytes).unwrap(),
        tail_logs
    );

    let subscribe_bytes: &[u8] = &[
        0x08, 0xd2, 0x09, // last_event_seq = 1 (1234)
        0x12, 0x12, b's', b'c', b'r', b'e', b'e', b'n', b'e', b'a', b's', b'e', b'.', b's', b'e',
        b'r', b'v', b'i', b'c', b'e', // unit_id = 2
    ];
    let subscribe = SubscribeUnitEventsRequest {
        last_event_seq: 1234,
        unit_id: "screenease.service".to_owned(),
    };
    assert_eq!(subscribe.encode_to_vec(), subscribe_bytes);
    assert_eq!(
        SubscribeUnitEventsRequest::decode(subscribe_bytes).unwrap(),
        subscribe
    );
}

#[test]
fn service_manager_unit_snapshot_legacy_additive_and_unknown_fields() {
    // Original .NET UnitSnapshot wire layout (fields 1..=15 only; no execution_mode or generation).
    let legacy_bytes: &[u8] = &[
        0x0a, 0x03, b's', b'v', b'c', // 1: unit_id
        0x12, 0x02, b's', b'e', // 2: tool_id
        0x1a, 0x02, b'S', b'E', // 3: display_name
        0x20, 0x03, // 4: state = ACTIVE
        0x28, 0x2a, // 5: pid = 42
        // 6: started_at = { seconds: 1_700_000_000, nanos: 500_000 }
        0x32, 0x0a, 0x08, 0x80, 0xe2, 0xcf, 0xaa, 0x06, 0x10, 0xa0, 0xc2, 0x1e,
        // 7: uptime = { seconds: 12 }
        0x3a, 0x02, 0x08, 0x0c, //
        0x42, 0x03, b'1', b'.', b'0', // 8: version
        0x48, 0x01, // 9: autostart = true
        0x52, 0x04, b'5', b'/', b'2', b's', // 10: restart_policy
        0x58, 0x02, // 11: restart_count = 2
        0x62, 0x03, b'e', b'r', b'r', // 12: last_error
        // 13: readiness (25 bytes)
        0x6a, 0x19, 0x08, 0x01, // ok = true
        0x12, 0x02, b'o', b'k', // message = "ok"
        0x1a, 0x04, b'p', b'i', b'p', b'e', // kind = "pipe"
        0x22, 0x07, b's', b'e', b'.', b'p', b'i', b'p', b'e', // address = "se.pipe"
        0x2a, 0x02, 0x08, 0x08, // timeout = { seconds: 8 }
        0x70, 0x01, // 14: exit_code = 1
        0x78, 0x09, // 15: event_seq = 9
    ];

    let legacy_decoded = UnitSnapshot::decode(legacy_bytes).unwrap();
    let expected_legacy = UnitSnapshot {
        unit_id: "svc".to_owned(),
        tool_id: "se".to_owned(),
        display_name: "SE".to_owned(),
        state: UnitState::Active as i32,
        pid: 42,
        started_at: Some(Timestamp {
            seconds: 1_700_000_000,
            nanos: 500_000,
        }),
        uptime: Some(Duration {
            seconds: 12,
            nanos: 0,
        }),
        version: "1.0".to_owned(),
        autostart: true,
        restart_policy: "5/2s".to_owned(),
        restart_count: 2,
        last_error: "err".to_owned(),
        readiness: Some(UnitReadiness {
            ok: true,
            message: "ok".to_owned(),
            kind: "pipe".to_owned(),
            address: "se.pipe".to_owned(),
            timeout: Some(Duration {
                seconds: 8,
                nanos: 0,
            }),
        }),
        exit_code: 1,
        event_seq: 9,
        execution_mode: String::new(),
        generation: 0,
    };
    assert_eq!(legacy_decoded, expected_legacy);
    // Default additive fields are omitted, so re-encoding stays byte-compatible with legacy hosts.
    assert_eq!(legacy_decoded.encode_to_vec(), legacy_bytes);

    // Embedded task snapshot exercises additive fields 16 and 17 (2-byte tags) and proto3 pid=0 omission.
    let embedded_bytes: &[u8] = &[
        0x0a, 0x03, b's', b'v', b'c', // 1: unit_id
        0x20, 0x03, // 4: state = ACTIVE (5: pid = 0 omitted)
        0x82, 0x01, 0x08, b'e', b'm', b'b', b'e', b'd', b'd', b'e', b'd', // 16: execution_mode
        0x88, 0x01, 0x07, // 17: generation = 7
    ];
    let embedded = UnitSnapshot {
        unit_id: "svc".to_owned(),
        state: UnitState::Active as i32,
        pid: 0,
        execution_mode: "embedded".to_owned(),
        generation: 7,
        ..Default::default()
    };
    assert_eq!(embedded.encode_to_vec(), embedded_bytes);
    assert_eq!(UnitSnapshot::decode(embedded_bytes).unwrap(), embedded);

    // Negative int32 exit_code encodes as a 10-byte two's-complement varint on the wire.
    let negative_exit_bytes: &[u8] = &[
        0x70, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01,
    ];
    let negative_exit = UnitSnapshot {
        exit_code: -1,
        ..Default::default()
    };
    assert_eq!(negative_exit.encode_to_vec(), negative_exit_bytes);
    assert_eq!(
        UnitSnapshot::decode(negative_exit_bytes).unwrap(),
        negative_exit
    );

    // Forward compatibility: unknown fields across all proto3 wire types (0, 2, 1, 5) are skipped cleanly.
    let mut with_unknown = legacy_bytes.to_vec();
    with_unknown.extend_from_slice(&[
        0x82, 0x01, 0x08, b'e', b'm', b'b', b'e', b'd', b'd', b'e', b'd', // 16: execution_mode
        0x88, 0x01, 0x07, // 17: generation = 7
        0x90, 0x01, 0x63, // 18: unknown varint (99)
        0x9a, 0x01, 0x06, b'f', b'u', b't', b'u', b'r', b'e', // 19: unknown len-delimited
        0xa1, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 20: unknown 64-bit
        0xad, 0x01, 0x07, 0x00, 0x00, 0x00, // 21: unknown 32-bit
    ]);
    let decoded_future = UnitSnapshot::decode(with_unknown.as_slice()).unwrap();
    let mut expected_future = expected_legacy;
    expected_future.execution_mode = "embedded".to_owned();
    expected_future.generation = 7;
    assert_eq!(decoded_future, expected_future);
}

#[test]
fn service_manager_event_and_log_entry_wire_tags_match_static_fixtures() {
    let event_bytes: &[u8] = &[
        0x08, 0x05, // 1: seq = 5
        0x12, 0x03, b's', b'v', b'c', // 2: unit_id
        0x1a, 0x0c, b's', b't', b'a', b't', b'e', b'-', b'c', b'h', b'a', b'n', b'g',
        b'e', // 3: type
        0x22, 0x06, 0x08, 0x80, 0xe2, 0xcf, 0xaa, 0x06, // 4: time
        // 5: payload = {"state":"active"}
        0x2a, 0x13, 0x0a, 0x11, 0x0a, 0x05, b's', b't', b'a', b't', b'e', 0x12, 0x08, 0x1a, 0x06,
        b'a', b'c', b't', b'i', b'v', b'e',
    ];
    let payload_json = json!({ "state": "active" });
    let event = UnitEvent {
        seq: 5,
        unit_id: "svc".to_owned(),
        r#type: "state-change".to_owned(),
        time: Some(Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
        payload: Some(json_to_struct(&payload_json)),
    };
    assert_eq!(event.encode_to_vec(), event_bytes);
    let decoded_event = UnitEvent::decode(event_bytes).unwrap();
    assert_eq!(decoded_event, event);
    assert_eq!(
        struct_to_json(&decoded_event.payload.unwrap()),
        payload_json
    );

    let log_bytes: &[u8] = &[
        0x0a, 0x06, 0x08, 0x80, 0xe2, 0xcf, 0xaa, 0x06, // 1: time
        0x12, 0x04, b'i', b'n', b'f', b'o', // 2: level
        0x1a, 0x04, b'c', b'o', b'r', b'e', // 3: category
        0x22, 0x05, b'r', b'e', b'a', b'd', b'y', // 4: message
        0x2a, 0x06, b's', b't', b'd', b'o', b'u', b't', // 5: stream
    ];
    let log_entry = ServiceLogEntry {
        time: Some(Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
        level: "info".to_owned(),
        category: "core".to_owned(),
        message: "ready".to_owned(),
        stream: "stdout".to_owned(),
    };
    assert_eq!(log_entry.encode_to_vec(), log_bytes);
    assert_eq!(ServiceLogEntry::decode(log_bytes).unwrap(), log_entry);
}

#[test]
fn host_control_desktop_request_wire_tags_match_static_fixtures() {
    let ping_req_bytes: &[u8] = &[0x0a, 0x06, b'D', b'E', b'V', b'B', b'O', b'X'];
    let ping_req = PingRequest {
        client_id: "DEVBOX".to_owned(),
    };
    assert_eq!(ping_req.encode_to_vec(), ping_req_bytes);
    assert_eq!(PingRequest::decode(ping_req_bytes).unwrap(), ping_req);

    let ping_resp_bytes: &[u8] = &[
        0x0a, 0x05, b'0', b'.', b'2', b'.', b'0', // 1: runner_version
        0x12, 0x07, b'r', b'u', b'n', b'n', b'i', b'n', b'g', // 2: state
    ];
    let ping_resp = PingResponse {
        runner_version: HOST_VERSION.to_owned(),
        state: "running".to_owned(),
    };
    assert_eq!(ping_resp.encode_to_vec(), ping_resp_bytes);
    assert_eq!(PingResponse::decode(ping_resp_bytes).unwrap(), ping_resp);

    assert_wire_roundtrip(
        &DashboardSnapshotRequest {
            locale: "zh-CN".to_owned(),
        },
        &[0x0a, 0x05, b'z', b'h', b'-', b'C', b'N'],
    );
    assert_wire_roundtrip(
        &ListToolsRequest {
            include_disabled: true,
        },
        &[0x08, 0x01],
    );
    assert_wire_roundtrip(
        &ListPackagesRequest {
            include_disabled: true,
        },
        &[0x08, 0x01],
    );
    assert_wire_roundtrip(
        &ListModulesRequest {
            include_disabled: true,
        },
        &[0x08, 0x01],
    );
    assert_wire_roundtrip(
        &GetToolRequest {
            tool_id: "screenease".to_owned(),
        },
        &[
            0x0a, 0x0a, b's', b'c', b'r', b'e', b'e', b'n', b'e', b'a', b's', b'e',
        ],
    );

    let publish_event_bytes: &[u8] = &[
        0x0a, 0x0a, b's', b'c', b'r', b'e', b'e', b'n', b'e', b'a', b's', b'e', // 1: tool_id
        0x12, 0x05, b's', b't', b'a', b't', b'e', // 2: topic
        0x1a, 0x0b, b'{', b'"', b'o', b'k', b'"', b':', b't', b'r', b'u', b'e',
        b'}', // 3: payload_json
    ];
    let publish_event = PublishToolEventRequest {
        tool_id: "screenease".to_owned(),
        topic: "state".to_owned(),
        payload_json: r#"{"ok":true}"#.to_owned(),
    };
    assert_wire_roundtrip(&publish_event, publish_event_bytes);

    assert_wire_roundtrip(
        &InstallPackageRequest {
            source_directory: "pkg".to_owned(),
        },
        &[0x0a, 0x03, b'p', b'k', b'g'],
    );
    assert_wire_roundtrip(
        &PackageOperationRequest {
            package_id: "pkg".to_owned(),
        },
        &[0x0a, 0x03, b'p', b'k', b'g'],
    );
    assert_wire_roundtrip(
        &GetModuleDetailRequest {
            module_id: "m".to_owned(),
        },
        &[0x0a, 0x01, b'm'],
    );
    assert_wire_roundtrip(
        &GetSettingsRequest {
            module_id: "m".to_owned(),
        },
        &[0x0a, 0x01, b'm'],
    );
    assert_wire_roundtrip(
        &GetSettingsSchemaRequest {
            module_id: "m".to_owned(),
        },
        &[0x0a, 0x01, b'm'],
    );
    assert_wire_roundtrip(
        &RestartRuntimeProcessRequest {
            transport_kind: "grpc".to_owned(),
            pool_key: "pool-a".to_owned(),
        },
        &[
            0x0a, 0x04, b'g', b'r', b'p', b'c', // 1: transport_kind
            0x12, 0x06, b'p', b'o', b'o', b'l', b'-', b'a', // 2: pool_key
        ],
    );

    // enabled = false omits field 2 tag in proto3.
    let disable_module_bytes: &[u8] = &[
        0x0a, 0x0c, b'd', b'o', b'u', b'b', b'a', b'o', b'-', b'a', b'g', b'e', b'n', b't',
    ];
    let disable_module = SetModuleEnabledRequest {
        module_id: "doubao-agent".to_owned(),
        enabled: false,
    };
    assert_wire_roundtrip(&disable_module, disable_module_bytes);

    assert_wire_roundtrip(
        &ListCommandsRequest {
            query: "adb".to_owned(),
            include_dynamic: true,
        },
        &[0x0a, 0x03, b'a', b'd', b'b', 0x10, 0x01],
    );
    assert_wire_roundtrip(
        &CancelCommandRequest {
            invocation_id: "inv-1".to_owned(),
        },
        &[0x0a, 0x05, b'i', b'n', b'v', b'-', b'1'],
    );
    assert_wire_roundtrip(
        &ListBrokerAuditRequest {
            module_id: "adb-forwarder".to_owned(),
            action_id: "net".to_owned(),
            limit: 50,
        },
        &[
            0x0a, 0x0d, b'a', b'd', b'b', b'-', b'f', b'o', b'r', b'w', b'a', b'r', b'd', b'e',
            b'r', // 1: module_id
            0x12, 0x03, b'n', b'e', b't', // 2: action_id
            0x18, 0x32, // 3: limit = 50
        ],
    );
    assert_wire_roundtrip(
        &SetNotificationReadStateRequest {
            notification_id: "n-1".to_owned(),
            is_read: true,
        },
        &[0x0a, 0x03, b'n', b'-', b'1', 0x10, 0x01],
    );

    let policy_bytes: &[u8] = &[
        0x0a, 0x04, b'g', b'r', b'p', b'c', // 1: transport_kind
        0x12, 0x06, b'p', b'o', b'o', b'l', b'-', b'a', // 2: pool_key
        0x18, 0x01, // 3: paused = true
        0x22, 0x05, b'm', b'a', b'i', b'n', b't', // 4: reason
        0x2a, 0x06, b'c', b'l', b'i', b'e', b'n', b't', // 5: source
        0x32, 0x06, 0x08, 0x80, 0xe2, 0xcf, 0xaa, 0x06, // 6: expires_at
    ];
    let policy_req = SetRuntimeProcessRestartPolicyRequest {
        transport_kind: "grpc".to_owned(),
        pool_key: "pool-a".to_owned(),
        paused: true,
        reason: "maint".to_owned(),
        source: "client".to_owned(),
        expires_at: Some(Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
    };
    assert_eq!(policy_req.encode_to_vec(), policy_bytes);
    assert_eq!(
        SetRuntimeProcessRestartPolicyRequest::decode(policy_bytes).unwrap(),
        policy_req
    );

    let open_shell_bytes: &[u8] = &[
        0x0a, 0x05, b't', b'o', b'o', b'l', b's', // 1: surface
        0x12, 0x04, b'm', b'a', b'i', b'n', // 2: target_id
        // 3: navigation (27 bytes)
        0x1a, 0x1b, 0x0a, 0x02, b's', b'e', // tool_id
        0x12, 0x04, b'm', b'a', b'i', b'n', // route_id
        // route_args = {"tab":"logs"}
        0x1a, 0x0f, 0x0a, 0x0d, 0x0a, 0x03, b't', b'a', b'b', 0x12, 0x06, 0x1a, 0x04, b'l', b'o',
        b'g', b's',
    ];
    let open_shell = OpenShellRequest {
        surface: "tools".to_owned(),
        target_id: "main".to_owned(),
        navigation: Some(NavigationTarget {
            tool_id: "se".to_owned(),
            route_id: "main".to_owned(),
            route_args: Some(json_to_struct(&json!({ "tab": "logs" }))),
        }),
    };
    assert_eq!(open_shell.encode_to_vec(), open_shell_bytes);
    assert_eq!(
        OpenShellRequest::decode(open_shell_bytes).unwrap(),
        open_shell
    );

    let nav_action_bytes: &[u8] = &[
        0x0a, 0x01, b'c', // 1: command_id
        0x12, 0x01, b'T', // 2: title
        0x1a, 0x01, b's', // 3: style
        0x22, 0x07, 0x0a, 0x02, b's', b'e', 0x12, 0x01, b'r', // 4: oneof navigation
    ];
    let nav_action = QuickAction {
        command_id: "c".to_owned(),
        title: "T".to_owned(),
        style: "s".to_owned(),
        target: Some(QuickActionTarget::Navigation(NavigationTarget {
            tool_id: "se".to_owned(),
            route_id: "r".to_owned(),
            route_args: None,
        })),
    };
    assert_eq!(nav_action.encode_to_vec(), nav_action_bytes);
    assert_eq!(QuickAction::decode(nav_action_bytes).unwrap(), nav_action);

    let cmd_action_bytes: &[u8] = &[
        0x0a, 0x01, b'c', // 1: command_id
        0x12, 0x01, b'T', // 2: title
        0x1a, 0x01, b's', // 3: style
        // 5: oneof command
        0x2a, 0x0a, 0x0a, 0x01, b'x', 0x1a, 0x05, b't', b'o', b'a', b's', b't',
    ];
    let cmd_action = QuickAction {
        command_id: "c".to_owned(),
        title: "T".to_owned(),
        style: "s".to_owned(),
        target: Some(QuickActionTarget::Command(CommandTarget {
            command_id: "x".to_owned(),
            preset_args: None,
            result_presentation: "toast".to_owned(),
        })),
    };
    assert_eq!(cmd_action.encode_to_vec(), cmd_action_bytes);
    assert_eq!(QuickAction::decode(cmd_action_bytes).unwrap(), cmd_action);

    assert_wire_roundtrip(
        &HostTailLogsRequest {
            module_id: "doubao-agent".to_owned(),
            cursor: "42".to_owned(),
        },
        &[
            0x0a, 0x0c, b'd', b'o', b'u', b'b', b'a', b'o', b'-', b'a', b'g', b'e', b'n',
            b't', // 1: module_id
            0x12, 0x02, b'4', b'2', // 2: cursor
        ],
    );
    assert_wire_roundtrip(
        &HostEventsRequest {
            last_event_seq: 1234,
        },
        &[0x08, 0xd2, 0x09],
    );
    assert_wire_roundtrip(&QuitRunnerRequest { restart: true }, &[0x08, 0x01]);
}

#[test]
fn host_control_execute_command_and_settings_json_struct_wire_fixtures() {
    let args_json = json!({
        "connectPort": 7555,
        "enabled": true,
        "listenHost": "0.0.0.0",
        "listenPort": 5555,
        "note": null
    });

    // Canonical BTreeMap-sorted encoding produced by prost_types::Struct.
    let entry_connect_port: &[u8] = &[
        0x0a, 0x18, 0x0a, 0x0b, b'c', b'o', b'n', b'n', b'e', b'c', b't', b'P', b'o', b'r', b't',
        0x12, 0x09, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x83, 0xbd, 0x40, // 7555.0_f64
    ];
    let entry_enabled: &[u8] = &[
        0x0a, 0x0d, 0x0a, 0x07, b'e', b'n', b'a', b'b', b'l', b'e', b'd', 0x12, 0x02, 0x20, 0x01,
    ];
    let entry_listen_host: &[u8] = &[
        0x0a, 0x17, 0x0a, 0x0a, b'l', b'i', b's', b't', b'e', b'n', b'H', b'o', b's', b't', 0x12,
        0x09, 0x1a, 0x07, b'0', b'.', b'0', b'.', b'0', b'.', b'0',
    ];
    let entry_listen_port: &[u8] = &[
        0x0a, 0x17, 0x0a, 0x0a, b'l', b'i', b's', b't', b'e', b'n', b'P', b'o', b'r', b't', 0x12,
        0x09, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0xb3, 0xb5, 0x40, // 5555.0_f64
    ];
    let entry_note: &[u8] = &[
        0x0a, 0x0a, 0x0a, 0x04, b'n', b'o', b't', b'e', 0x12, 0x02, 0x08, 0x00,
    ];

    let header: &[u8] = &[
        0x0a, 0x05, b'i', b'n', b'v', b'-', b'1', // 1: invocation_id
        // 2: command_id = "adb-forwarder.portproxy.apply" (29 bytes)
        0x12, 0x1d, b'a', b'd', b'b', b'-', b'f', b'o', b'r', b'w', b'a', b'r', b'd', b'e', b'r',
        b'.', b'p', b'o', b'r', b't', b'p', b'r', b'o', b'x', b'y', b'.', b'a', b'p', b'p', b'l',
        b'y', // 3: args (103 bytes)
        0x1a, 0x67,
    ];

    let mut canonical_bytes = Vec::new();
    canonical_bytes.extend_from_slice(header);
    for entry in [
        entry_connect_port,
        entry_enabled,
        entry_listen_host,
        entry_listen_port,
        entry_note,
    ] {
        canonical_bytes.extend_from_slice(entry);
    }

    // Legacy .NET Dictionary/JsonObject may emit map entries in arbitrary order.
    let mut unsorted_bytes = Vec::new();
    unsorted_bytes.extend_from_slice(header);
    for entry in [
        entry_note,
        entry_listen_port,
        entry_enabled,
        entry_listen_host,
        entry_connect_port,
    ] {
        unsorted_bytes.extend_from_slice(entry);
    }

    let req = ExecuteCommandRequest {
        invocation_id: "inv-1".to_owned(),
        command_id: "adb-forwarder.portproxy.apply".to_owned(),
        args: Some(json_to_struct(&args_json)),
    };
    assert_eq!(req.encode_to_vec(), canonical_bytes);

    let decoded_unsorted = ExecuteCommandRequest::decode(unsorted_bytes.as_slice()).unwrap();
    assert_eq!(decoded_unsorted, req);
    assert_eq!(
        struct_to_json(&decoded_unsorted.args.unwrap()),
        args_json
    );

    // Absent args field and explicit empty Struct both map to {}.
    let no_args_bytes: &[u8] = &[0x0a, 0x05, b'i', b'n', b'v', b'-', b'1'];
    let no_args = ExecuteCommandRequest::decode(no_args_bytes).unwrap();
    assert!(no_args.args.is_none());
    assert_eq!(struct_to_json(&no_args.args.unwrap_or_default()), json!({}));

    let empty_struct_args_bytes: &[u8] = &[0x0a, 0x05, b'i', b'n', b'v', b'-', b'1', 0x1a, 0x00];
    let empty_struct_args = ExecuteCommandRequest::decode(empty_struct_args_bytes).unwrap();
    assert_eq!(empty_struct_args.args, Some(Struct::default()));
    assert_eq!(
        struct_to_json(&empty_struct_args.args.unwrap()),
        json!({})
    );

    // Permission-required response carrying nested error_details Struct + ListValue.
    let resp_bytes: &[u8] = &[
        0x0a, 0x05, b'i', b'n', b'v', b'-', b'1', // 1: invocation_id
        // 2: state = "permission-required" (19 bytes)
        0x12, 0x13, b'p', b'e', b'r', b'm', b'i', b's', b's', b'i', b'o', b'n', b'-', b'r', b'e',
        b'q', b'u', b'i', b'r', b'e', b'd', //
        0x1a, 0x03, b'b', b'a', b'd', // 3: summary
        0x22, 0x03, b'n', b'e', b't', // 4: log_cursor
        // 5: error_code = "MPT_PERMISSION_REQUIRED" (23 bytes)
        0x2a, 0x17, b'M', b'P', b'T', b'_', b'P', b'E', b'R', b'M', b'I', b'S', b'S', b'I', b'O',
        b'N', b'_', b'R', b'E', b'Q', b'U', b'I', b'R', b'E', b'D', //
        0x32, 0x03, b'b', b'a', b'd', // 6: error_message
        0x38, 0x01, // 7: retryable = true
        // 8: error_details = {"actionId":"network.portproxy.apply","rollback":["undo"]} (63 bytes)
        0x42, 0x3f, //
        0x0a, 0x25, 0x0a, 0x08, b'a', b'c', b't', b'i', b'o', b'n', b'I', b'd', 0x12, 0x19, 0x1a,
        0x17, b'n', b'e', b't', b'w', b'o', b'r', b'k', b'.', b'p', b'o', b'r', b't', b'p', b'r',
        b'o', b'x', b'y', b'.', b'a', b'p', b'p', b'l', b'y', //
        0x0a, 0x16, 0x0a, 0x08, b'r', b'o', b'l', b'l', b'b', b'a', b'c', b'k', 0x12, 0x0a, 0x32,
        0x08, 0x0a, 0x06, 0x1a, 0x04, b'u', b'n', b'd', b'o',
    ];
    let details_json = json!({
        "actionId": "network.portproxy.apply",
        "rollback": ["undo"]
    });
    let resp = CommandExecutionResponse {
        invocation_id: "inv-1".to_owned(),
        state: "permission-required".to_owned(),
        summary: "bad".to_owned(),
        log_cursor: "net".to_owned(),
        error_code: "MPT_PERMISSION_REQUIRED".to_owned(),
        error_message: "bad".to_owned(),
        retryable: true,
        error_details: Some(json_to_struct(&details_json)),
    };
    assert_eq!(resp.encode_to_vec(), resp_bytes);
    let decoded_resp = CommandExecutionResponse::decode(resp_bytes).unwrap();
    assert_eq!(decoded_resp, resp);
    assert_eq!(
        struct_to_json(&decoded_resp.error_details.unwrap()),
        details_json
    );

    // UpdateSettingsRequest covers explicit proto3 oneof emission for null, false, 0.0, "", [], {}.
    let patch_json = json!({
        "a": null,
        "b": false,
        "c": 0,
        "d": "",
        "e": [],
        "f": {},
        "g": -7,
        "h": { "k": 0.75 },
        "i": [42]
    });
    let update_settings_bytes: &[u8] = &[
        0x0a, 0x01, b'm', // 1: module_id
        0x10, 0x03, // 2: expected_revision = 3
        0x1a, 0x7a, // 3: patch (122 bytes)
        0x0a, 0x07, 0x0a, 0x01, b'a', 0x12, 0x02, 0x08, 0x00, // null_value = 0
        0x0a, 0x07, 0x0a, 0x01, b'b', 0x12, 0x02, 0x20, 0x00, // bool_value = false
        0x0a, 0x0e, 0x0a, 0x01, b'c', 0x12, 0x09, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, // number_value = 0.0
        0x0a, 0x07, 0x0a, 0x01, b'd', 0x12, 0x02, 0x1a, 0x00, // string_value = ""
        0x0a, 0x07, 0x0a, 0x01, b'e', 0x12, 0x02, 0x32, 0x00, // list_value = []
        0x0a, 0x07, 0x0a, 0x01, b'f', 0x12, 0x02, 0x2a, 0x00, // struct_value = {}
        0x0a, 0x0e, 0x0a, 0x01, b'g', 0x12, 0x09, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1c,
        0xc0, // number_value = -7.0
        0x0a, 0x17, 0x0a, 0x01, b'h', 0x12, 0x12, 0x2a, 0x10, 0x0a, 0x0e, 0x0a, 0x01, b'k', 0x12,
        0x09, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xe8, 0x3f, // {"k": 0.75}
        0x0a, 0x12, 0x0a, 0x01, b'i', 0x12, 0x0d, 0x32, 0x0b, 0x0a, 0x09, 0x11, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x45, 0x40, // [42.0]
    ];
    let update_settings = UpdateSettingsRequest {
        module_id: "m".to_owned(),
        expected_revision: 3,
        patch: Some(json_to_struct(&patch_json)),
    };
    assert_eq!(update_settings.encode_to_vec(), update_settings_bytes);
    let decoded_settings = UpdateSettingsRequest::decode(update_settings_bytes).unwrap();
    assert_eq!(decoded_settings, update_settings);
    assert_eq!(
        struct_to_json(&decoded_settings.patch.unwrap()),
        patch_json
    );
}

#[test]
fn host_control_additive_fields_preserve_legacy_compatibility() {
    assert_eq!(NotificationReadFilter::All as i32, 0);
    assert_eq!(NotificationReadFilter::Read as i32, 1);
    assert_eq!(NotificationReadFilter::Unread as i32, 2);

    // ListNotificationsRequest: legacy fields 1..=2 vs additive fields 3..=6 + unknown field 7.
    let legacy_list_notif: &[u8] = &[
        0x0a, 0x0c, b'd', b'o', b'u', b'b', b'a', b'o', b'-', b'a', b'g', b'e', b'n',
        b't', // 1: module_id
        0x10, 0x32, // 2: limit = 50
    ];
    let decoded_list_notif = ListNotificationsRequest::decode(legacy_list_notif).unwrap();
    assert_eq!(
        decoded_list_notif,
        ListNotificationsRequest {
            module_id: "doubao-agent".to_owned(),
            limit: 50,
            read_filter: NotificationReadFilter::All as i32,
            since: None,
            until: None,
            level: String::new(),
        }
    );
    assert_eq!(decoded_list_notif.encode_to_vec(), legacy_list_notif);

    let mut additive_list_notif = legacy_list_notif.to_vec();
    additive_list_notif.extend_from_slice(&[
        0x18, 0x02, // 3: read_filter = UNREAD
        0x22, 0x06, 0x08, 0x80, 0xe2, 0xcf, 0xaa, 0x06, // 4: since = 1_700_000_000
        0x2a, 0x06, 0x08, 0x81, 0xe2, 0xcf, 0xaa, 0x06, // 5: until = 1_700_000_001
        0x32, 0x07, b'w', b'a', b'r', b'n', b'i', b'n', b'g', // 6: level
    ]);
    let full_list_notif = ListNotificationsRequest {
        module_id: "doubao-agent".to_owned(),
        limit: 50,
        read_filter: NotificationReadFilter::Unread as i32,
        since: Some(Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
        until: Some(Timestamp {
            seconds: 1_700_000_001,
            nanos: 0,
        }),
        level: "warning".to_owned(),
    };
    assert_eq!(full_list_notif.encode_to_vec(), additive_list_notif);
    let mut future_list_notif = additive_list_notif;
    future_list_notif.extend_from_slice(&[0x3a, 0x06, b'f', b'u', b't', b'u', b'r', b'e']);
    assert_eq!(
        ListNotificationsRequest::decode(future_list_notif.as_slice()).unwrap(),
        full_list_notif
    );

    // NotificationItem: legacy fields 1..=6 vs additive fields 7..=10.
    let mut legacy_notif_item = Vec::new();
    legacy_notif_item.extend_from_slice(&[0x0a, 0x03, b'n', b'-', b'1']); // 1: id
    legacy_notif_item.extend_from_slice(&[0x12, 0x06]); // 2: time
    legacy_notif_item.extend_from_slice(TS_MSG_1700000000);
    legacy_notif_item.extend_from_slice(&[
        0x1a, 0x01, b'm', // 3: module_id
        0x22, 0x04, b'i', b'n', b'f', b'o', // 4: level
        0x2a, 0x02, b'H', b'i', // 5: title
        0x32, 0x04, b'B', b'o', b'd', b'y', // 6: body
    ]);
    let decoded_notif_item = NotificationItem::decode(legacy_notif_item.as_slice()).unwrap();
    let expected_notif_item = NotificationItem {
        id: "n-1".to_owned(),
        time: Some(Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
        module_id: "m".to_owned(),
        level: "info".to_owned(),
        title: "Hi".to_owned(),
        body: "Body".to_owned(),
        is_read: false,
        is_truncated: false,
        original_bytes: 0,
        retained_bytes: 0,
    };
    assert_eq!(decoded_notif_item, expected_notif_item);
    assert_eq!(decoded_notif_item.encode_to_vec(), legacy_notif_item);

    let mut additive_notif_item = legacy_notif_item;
    additive_notif_item.extend_from_slice(&[
        0x38, 0x01, // 7: is_read = true
        0x40, 0x01, // 8: is_truncated = true
        0x48, 0xc8, 0x01, // 9: original_bytes = 200
        0x50, 0x2a, // 10: retained_bytes = 42
    ]);
    let mut full_notif_item = expected_notif_item;
    full_notif_item.is_read = true;
    full_notif_item.is_truncated = true;
    full_notif_item.original_bytes = 200;
    full_notif_item.retained_bytes = 42;
    assert_eq!(full_notif_item.encode_to_vec(), additive_notif_item);
    assert_eq!(
        NotificationItem::decode(additive_notif_item.as_slice()).unwrap(),
        full_notif_item
    );

    // SettingsSnapshot: legacy fields 1..=4 vs additive fields 5..=6.
    let mut legacy_snapshot = Vec::new();
    legacy_snapshot.extend_from_slice(&[
        0x0a, 0x01, b'm', // 1: module_id
        0x10, 0x05, // 2: revision = 5
        0x1a, 0x00, // 3: values = {}
        0x22, 0x06, // 4: updated_at
    ]);
    legacy_snapshot.extend_from_slice(TS_MSG_1700000000);
    let decoded_snapshot = SettingsSnapshot::decode(legacy_snapshot.as_slice()).unwrap();
    let expected_snapshot = SettingsSnapshot {
        module_id: "m".to_owned(),
        revision: 5,
        values: Some(Struct::default()),
        updated_at: Some(Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
        apply_state: String::new(),
        apply_message: String::new(),
    };
    assert_eq!(decoded_snapshot, expected_snapshot);
    assert_eq!(decoded_snapshot.encode_to_vec(), legacy_snapshot);

    let mut additive_snapshot = legacy_snapshot;
    additive_snapshot.extend_from_slice(&[
        0x2a, 0x07, b'a', b'p', b'p', b'l', b'i', b'e', b'd', // 5: apply_state
        0x32, 0x04, b'l', b'i', b'v', b'e', // 6: apply_message
    ]);
    let mut full_snapshot = expected_snapshot;
    full_snapshot.apply_state = "applied".to_owned();
    full_snapshot.apply_message = "live".to_owned();
    assert_eq!(full_snapshot.encode_to_vec(), additive_snapshot);
    assert_eq!(
        SettingsSnapshot::decode(additive_snapshot.as_slice()).unwrap(),
        full_snapshot
    );

    // RuntimeDiagnostics: legacy fields without 19/20 vs additive HistoryBufferStats (2-byte tags).
    let legacy_diag: &[u8] = &[
        0x0a, 0x05, b'0', b'.', b'2', b'.', b'0', // 1: runner_version
        0x12, 0x03, b'1', b'.', b'0', // 2: host_control_protocol_version
        0x50, 0x05, // 10: current_event_seq = 5
    ];
    let decoded_diag = RuntimeDiagnostics::decode(legacy_diag).unwrap();
    let expected_diag = RuntimeDiagnostics {
        runner_version: "0.2.0".to_owned(),
        host_control_protocol_version: "1.0".to_owned(),
        current_event_seq: 5,
        ..Default::default()
    };
    assert_eq!(decoded_diag, expected_diag);
    assert_eq!(decoded_diag.encode_to_vec(), legacy_diag);

    let mut additive_diag = legacy_diag.to_vec();
    additive_diag.extend_from_slice(&[
        // 19: command_history_buffer (18 bytes)
        0x9a, 0x01, 0x12, 0x08, 0x03, // 1: retained_count = 3
        0x10, 0xc8, 0x01, // 2: retained_bytes = 200
        0x18, 0x0a, // 3: max_entries = 10
        0x20, 0xd2, 0x09, // 4: max_bytes = 1234
        0x28, 0x32, // 5: max_record_bytes = 50
        0x30, 0x04, // 6: added_count = 4
        0x38, 0x01, // 7: evicted_count = 1
        0x78, 0x02, // 15: unretained_completion_count = 2
        // 20: notification_history_buffer (14 bytes)
        0xa2, 0x01, 0x0e, 0x08, 0x01, // 1: retained_count = 1
        0x58, 0x01, // 11: unread_count = 1
        0x60, 0x02, // 12: evicted_unread_count = 2
        0x72, 0x06, 0x08, 0x80, 0xe2, 0xcf, 0xaa, 0x06, // 14: last_evicted_unread_record_time
    ]);
    let mut full_diag = expected_diag;
    full_diag.command_history_buffer = Some(HistoryBufferStats {
        retained_count: 3,
        retained_bytes: 200,
        max_entries: 10,
        max_bytes: 1234,
        max_record_bytes: 50,
        added_count: 4,
        evicted_count: 1,
        unretained_completion_count: 2,
        ..Default::default()
    });
    full_diag.notification_history_buffer = Some(HistoryBufferStats {
        retained_count: 1,
        unread_count: 1,
        evicted_unread_count: 2,
        last_evicted_unread_record_time: Some(Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
        ..Default::default()
    });
    assert_eq!(full_diag.encode_to_vec(), additive_diag);

    // Field 21 is now a length-delimited resource sample. Keep the exact old
    // payload checks above, including absence of this field for older senders.
    let mut with_resources = additive_diag;
    with_resources.extend_from_slice(&[
        0xaa, 0x01, 0x0a, // 21: core_resources, length 10
        0x08, 0x2a, // pid = 42
        0x10, 0x00, // private_bytes = present zero
        0x18, 0x02, // resident_bytes
        0x20, 0x03, // cpu_time_us
        0x28, 0x04, // physical_footprint_bytes
    ]);
    full_diag.core_resources = Some(mpt_protocol::host::RuntimeResourceSample {
        pid: 42,
        private_bytes: Some(0),
        resident_bytes: Some(2),
        cpu_time_us: Some(3),
        physical_footprint_bytes: Some(4),
    });
    assert_eq!(full_diag.encode_to_vec(), with_resources);
    assert_eq!(RuntimeDiagnostics::decode(with_resources.as_slice()).unwrap(), full_diag);

    let mut future_diag = with_resources;
    future_diag.extend_from_slice(&[0xc0, 0x3e, 0x01]); // 1000: unknown future varint
    assert_eq!(
        RuntimeDiagnostics::decode(future_diag.as_slice()).unwrap(),
        full_diag
    );
}

#[test]
fn json_struct_wire_edge_cases_match_legacy_mapper() {
    // Timestamp fixture helper sanity check.
    assert_eq!(
        Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }
        .encode_to_vec(),
        TS_MSG_1700000000
    );
    let expected_ts_msg = [&[0x08u8][..], TS_1700000000].concat();
    assert_eq!(TS_MSG_1700000000, expected_ts_msg.as_slice());

    // Exact IEEE 754 integer boundaries stay integers; non-finite and unset values become null.
    let max_exact = Value {
        kind: Some(Kind::NumberValue(9_007_199_254_740_992.0)),
    };
    let min_exact = Value {
        kind: Some(Kind::NumberValue(-9_007_199_254_740_992.0)),
    };
    assert_eq!(
        value_to_json(&Value::decode(max_exact.encode_to_vec().as_slice()).unwrap()),
        json!(9_007_199_254_740_992i64)
    );
    assert_eq!(
        value_to_json(&Value::decode(min_exact.encode_to_vec().as_slice()).unwrap()),
        json!(-9_007_199_254_740_992i64)
    );

    let neg_zero = value_to_json(&Value {
        kind: Some(Kind::NumberValue(-0.0)),
    });
    assert!(neg_zero.is_f64());
    assert_eq!(neg_zero.as_f64(), Some(-0.0));

    for special in [
        Value { kind: None },
        Value {
            kind: Some(Kind::NullValue(NullValue::NullValue as i32)),
        },
        Value {
            kind: Some(Kind::NumberValue(f64::NAN)),
        },
        Value {
            kind: Some(Kind::NumberValue(f64::INFINITY)),
        },
        Value {
            kind: Some(Kind::NumberValue(f64::NEG_INFINITY)),
        },
    ] {
        let round_tripped = Value::decode(special.encode_to_vec().as_slice()).unwrap();
        assert_eq!(value_to_json(&round_tripped), JsonValue::Null);
    }

    // Non-object JSON arguments yield an empty Struct (0 bytes on the wire).
    for non_object in [json!(null), json!(true), json!(7), json!("x"), json!([1])] {
        assert_eq!(json_to_struct(&non_object).encode_to_vec(), b"");
    }
}
