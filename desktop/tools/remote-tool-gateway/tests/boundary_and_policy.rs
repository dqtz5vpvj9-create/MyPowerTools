#![cfg(feature = "backend")]

use std::net::IpAddr;

use mpt_remote_tool_gateway::{
    HostCommandDescriptor, connection_code::{self, ControlConnection},
    crypto, policy::{self, ConfirmationRequirement},
    redaction, tailnet, wire,
};
use serde_json::{Map, Value, json};

#[test]
fn sha256_matches_nist_test_vectors() {
    assert_eq!(
        crypto::hex_lower(&crypto::sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        crypto::hex_lower(&crypto::sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        crypto::hex_lower(&crypto::sha256(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    assert!(crypto::fixed_time_eq_32(&crypto::sha256(b"abc"), &crypto::sha256(b"abc")));
    assert!(!crypto::fixed_time_eq_32(&crypto::sha256(b"abc"), &crypto::sha256(b"abd")));
}

#[test]
fn base64url_roundtrips_and_rejects_bad_input() {
    for len in 0..=64 {
        let input: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
        let encoded = crypto::base64url_encode(&input);
        assert!(!encoded.contains('+'));
        assert!(!encoded.contains('/'));
        assert!(!encoded.contains('='));
        assert_eq!(crypto::base64url_decode(&encoded).unwrap(), input);
    }
    assert!(crypto::base64url_decode("a").is_err());
    assert!(crypto::base64url_decode("not-base64!!").is_err());
}

#[test]
fn rfc3339_formatting_matches_known_epoch_values() {
    assert_eq!(crypto::format_unix_rfc3339(0, 0), "1970-01-01T00:00:00.000000Z");
    assert_eq!(
        crypto::format_unix_rfc3339(1_700_000_000, 123_456),
        "2023-11-14T22:13:20.123456Z"
    );
}

#[test]
fn connection_code_roundtrips_and_redacts_token_from_preview_and_debug() {
    let token = crypto::base64url_encode(&[0x5a; 32]);
    let conn = ControlConnection {
        version: 1,
        endpoint: "http://100.64.0.2:49541".to_owned(),
        grant_id: "g-0123456789abcdef".to_owned(),
        device_name: "工作电脑".to_owned(),
        token: token.clone(),
    };
    let code = connection_code::encode(&conn);
    assert!(code.starts_with("mpt://control/"));
    assert!(!code.contains('+'));
    assert!(!code["mpt://control/".len()..].contains('/'));

    let decoded = connection_code::try_decode(&code).expect("decode valid control code");
    assert_eq!(decoded, conn);

    let preview = connection_code::describe(&code).expect("preview");
    assert!(preview.contains("工作电脑"));
    assert!(!preview.contains(&token));

    let dbg = format!("{decoded:?}");
    assert!(!dbg.contains(&token));
    assert!(dbg.contains("****"));
}

#[test]
fn connection_code_rejects_foreign_malformed_non_tailnet_and_bad_versions() {
    assert!(connection_code::try_decode("mpt://pair/AAAA").unwrap_err().contains("文件互传"));
    assert!(connection_code::try_decode("mpt://cloud/AAAA").unwrap_err().contains("文件互传"));
    assert!(connection_code::try_decode("https://100.64.0.2:49541/").unwrap_err().contains("mpt://control/"));
    assert!(connection_code::try_decode("mpt://control/not-base64!!").unwrap_err().contains("解析"));

    let token = crypto::base64url_encode(&[0x33; 32]);
    for bad_ep in [
        "http://192.168.1.10:49541",
        "http://10.0.0.5:49541",
        "http://8.8.8.8:49541",
        "https://100.64.0.2:49541",
        "http://example.com:49541",
        "http://0.0.0.0:49541",
        "http://127.0.0.1:49541",
    ] {
        let code = connection_code::encode(&ControlConnection {
            version: 1,
            endpoint: bad_ep.to_owned(),
            grant_id: "g-0123456789abcdef".to_owned(),
            device_name: "电脑".to_owned(),
            token: token.clone(),
        });
        assert!(
            connection_code::try_decode(&code).unwrap_err().contains("Tailscale"),
            "endpoint {bad_ep} must be rejected"
        );
    }

    let wrong_ver = connection_code::encode(&ControlConnection {
        version: 2,
        endpoint: "http://100.64.0.2:49541".to_owned(),
        grant_id: "g-0123456789abcdef".to_owned(),
        device_name: "电脑".to_owned(),
        token: token.clone(),
    });
    assert!(connection_code::try_decode(&wrong_ver).unwrap_err().contains("版本"));

    let short_tok = connection_code::encode(&ControlConnection {
        version: 1,
        endpoint: "http://100.64.0.2:49541".to_owned(),
        grant_id: "g-0123456789abcdef".to_owned(),
        device_name: "电脑".to_owned(),
        token: "short".to_owned(),
    });
    assert!(connection_code::try_decode(&short_tok).unwrap_err().contains("凭据"));
}

#[test]
fn tailnet_classification_and_peer_gate() {
    let cases = [
        ("100.64.0.1", true),
        ("100.127.255.254", true),
        ("100.63.255.255", false),
        ("100.128.0.1", false),
        ("192.168.1.1", false),
        ("0.0.0.0", false),
        ("8.8.8.8", false),
        ("fd7a:115c:a1e0::5", true),
        ("fd00::1", false),
        ("::ffff:100.64.0.9", true),
    ];
    for (addr, expected) in cases {
        let ip: IpAddr = addr.parse().unwrap();
        assert_eq!(tailnet::is_tailnet(ip), expected, "addr={addr}");
    }

    assert!(tailnet::is_peer_allowed("100.64.0.9".parse().unwrap(), false));
    assert!(!tailnet::is_peer_allowed("127.0.0.1".parse().unwrap(), false));
    assert!(tailnet::is_peer_allowed("127.0.0.1".parse().unwrap(), true));
    assert!(!tailnet::is_peer_allowed("192.168.1.4".parse().unwrap(), true));
    assert!(!tailnet::is_peer_allowed("8.8.8.8".parse().unwrap(), true));

    for bad in ["", "0.0.0.0", "::", "*", "+", "any", "my-laptop", "100.64.0.2.example.com", "100.200.1.1"] {
        assert!(tailnet::try_parse_tailnet(bad).is_none(), "bad={bad}");
    }
    assert_eq!(
        tailnet::try_parse_tailnet("100.64.0.2").unwrap().to_string(),
        "100.64.0.2"
    );
}

#[test]
fn command_policy_classifies_elevation_approvals_and_management() {
    let base = HostCommandDescriptor {
        command_id: "demo.status".to_owned(),
        module_id: "demo".to_owned(),
        title: "状态".to_owned(),
        subtitle: String::new(),
        danger_level: String::new(),
        requires_elevation: false,
        supports_progress: false,
        supports_cancellation: true,
        parameters: Vec::new(),
        constraints: Vec::new(),
        execution: None,
    };

    assert!(!policy::is_elevated(&base));
    assert_eq!(policy::evaluate(&base).requirement, ConfirmationRequirement::None);

    let mut elevated = base.clone();
    elevated.requires_elevation = true;
    assert!(policy::is_elevated(&elevated));
    assert_eq!(policy::evaluate(&elevated).requirement, ConfirmationRequirement::Desktop);

    let mut constrained = base.clone();
    constrained.constraints = vec!["requiresElevatedWrites".to_owned()];
    assert!(policy::is_elevated(&constrained));

    let mut broker_exec = Map::new();
    broker_exec.insert("type".to_owned(), json!("broker.request"));
    let mut broker = base.clone();
    broker.execution = Some(broker_exec);
    assert!(policy::is_elevated(&broker));
    assert_eq!(policy::evaluate(&broker).kind, "broker");

    for kind in ["desktop", "danger", "elevated", "broker"] {
        let mut exec = Map::new();
        exec.insert("approval".to_owned(), json!(kind));
        let mut cmd = base.clone();
        cmd.execution = Some(exec);
        let d = policy::evaluate(&cmd);
        assert_eq!(d.requirement, ConfirmationRequirement::Desktop);
        assert_eq!(d.kind, kind);
        assert!(!d.reason.is_empty());
        assert_eq!(policy::is_elevated(&cmd), kind == "elevated");
    }

    let mut unsup_exec = Map::new();
    unsup_exec.insert("approval".to_owned(), json!("uac-prompt"));
    let mut unsup = base.clone();
    unsup.execution = Some(unsup_exec);
    let d = policy::evaluate(&unsup);
    assert_eq!(d.requirement, ConfirmationRequirement::Unsupported);
    assert!(d.kind.contains("uac-prompt"));

    let mut none_danger = base.clone();
    none_danger.danger_level = "danger".to_owned();
    let mut none_exec = Map::new();
    none_exec.insert("approval".to_owned(), json!("none"));
    none_danger.execution = Some(none_exec);
    assert_eq!(policy::evaluate(&none_danger).requirement, ConfirmationRequirement::Desktop);

    assert!(policy::is_gateway_management_command(
        "remote-tool-gateway.grant.create",
        "remote-tool-gateway",
        "remote-tool-gateway"
    ));
    assert!(policy::is_gateway_management_command(
        "remote-tool-gateway.inspect",
        "other",
        "remote-tool-gateway"
    ));
    assert!(!policy::is_gateway_management_command(
        "input-monitor.status",
        "input-monitor",
        "remote-tool-gateway"
    ));
    // UTF-8 prefix safety check.
    assert!(!policy::is_gateway_management_command("你好世界命令测试", "other", "remote-tool-gateway"));

    // Execution constraints and forbidden shell/elevation execution types fail closed.
    let mut exec_constraints = Map::new();
    exec_constraints.insert("constraints".to_owned(), json!(["requiresElevatedWrites"]));
    let mut nested_elevated = base.clone();
    nested_elevated.execution = Some(exec_constraints);
    assert!(policy::is_elevated(&nested_elevated));
    assert_eq!(
        policy::evaluate(&nested_elevated).requirement,
        ConfirmationRequirement::Desktop
    );

    for bad_type in ["shell", "cmd", "powershell", "pwsh", "bash", "sh", "elevate", "elevated", "sudo", "runas"] {
        let mut exec = Map::new();
        exec.insert("type".to_owned(), json!(bad_type));
        let mut cmd = base.clone();
        cmd.execution = Some(exec);
        assert!(policy::is_forbidden_execution_type(&cmd), "type={bad_type}");
        let d = policy::evaluate(&cmd);
        assert_eq!(d.requirement, ConfirmationRequirement::Unsupported, "type={bad_type}");
        assert!(d.kind.starts_with("forbidden-execution:"), "type={bad_type}");
    }
}

#[test]
fn redaction_and_error_envelope_bound_and_scrub_secrets() {
    let args = json!({
        "commandId": "svc.restart",
        "adminPassword": "hunter2",
        "peer_token": "abcdef0123456789",
        "nested": { "a": 1, "b": 2 },
        "items": [1, 2, 3],
    });
    let summary = redaction::summarize_args(args.as_object().unwrap(), 400);
    assert!(summary.contains("commandId=svc.restart"));
    assert!(summary.contains("****"));
    assert!(!summary.contains("hunter2"));
    assert!(!summary.contains("abcdef0123456789"));
    assert!(summary.contains("{2 项}"));
    assert!(summary.contains("[3 项]"));

    let scrubbed = redaction::redact_text(
        "Authorization: Bearer supersecretvalue {\"relayPassword\":\"pw123\"} mpt://control/abcDEF_123 好mpt://pair/xyz",
    );
    assert!(!scrubbed.contains("supersecretvalue"));
    assert!(!scrubbed.contains("pw123"));
    assert!(!scrubbed.contains("abcDEF_123"));
    assert!(!scrubbed.contains("xyz"));
    assert!(scrubbed.contains("mpt://connection/****"));

    let body = wire::error_body("unauthorized", &"好".repeat(wire::MAX_MESSAGE_LENGTH * 3));
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["error"]["code"], "unauthorized");
    assert_eq!(
        parsed["error"]["message"].as_str().unwrap().chars().count(),
        wire::MAX_MESSAGE_LENGTH
    );
}
