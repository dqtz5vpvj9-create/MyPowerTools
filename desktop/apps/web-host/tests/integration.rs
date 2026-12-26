use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mpt_web::{
    BackendLaunchConfig, CliCommand, CloudAuthorizationResult, CloudLoginHost, CloudNavigationAction,
    CloudProvider, DEFAULT_IDLE_SUSPEND_AFTER, EphemeralProfileGuard, ExternalFallbackPolicy,
    ExternalUrlLauncher, HostBounds, HostCommand, HostError, HostEvent, HostEventPayload,
    InstanceKey, MAXIMUM_FRAME_LENGTH, ManualClock, NormalizedOrigin, OriginPolicy,
    PROTOCOL_VERSION, ParentWatcher, PrivacyBoundary, ProcessProbe, SurfaceKind, SurfaceRequest,
    SurfaceState, WebBackend, WebBackendFactory, WebPermission, WebPrivileges,
    WebShortcutBinding, WebShortcutConfiguration, WebShortcutMessage, baidu_refresh_token,
    build_document_start_script, classify_cloud_navigation, create_bridge_failure,
    derive_tool_id_from_file_name, extract_quark_cookie, is_quick_panel_candidate,
    is_supported_tool_id, normalize_quick_panel, parse_baidu_login_url_from_openlist,
    parse_cli_args, parse_cloud_login_stdout, parse_supported_web_uri, read_bounded_frame,
    redact_secrets, sanitize_url_for_log, validate_parent_pid,
};
use serde_json::{Value, json};
use url::Url;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn path(&self)->&std::path::Path{&self.path}
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn non_self_pid() -> String {
    let self_pid = std::process::id();
    let other = if self_pid == u32::MAX - 1 {
        u32::MAX - 2
    } else {
        u32::MAX - 1
    };
    other.to_string()
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn baidu_payload_fragment(driver: &str) -> String {
    let json = format!("{{\"driver_txt\":\"{driver}\",\"refresh_token\":\"test-only-credential\"}}");
    encode_base64(json.as_bytes())
}

#[derive(Default)]
struct BackendCounters {
    created: u64,
    suspended: u64,
    closed: u64,
    navigated: Vec<String>,
    bridge_messages: Vec<Value>,
}

struct FakeBackend {
    counters: Arc<Mutex<BackendCounters>>,
}

impl WebBackend for FakeBackend {
    fn navigate(&mut self, source: &Url) -> Result<(), HostError> {
        self.counters
            .lock()
            .unwrap()
            .navigated
            .push(source.as_str().to_owned());
        Ok(())
    }

    fn reload(&mut self) -> Result<(), HostError> {
        Ok(())
    }

    fn apply_bounds(&mut self, _bounds: HostBounds) -> Result<(), HostError> {
        Ok(())
    }

    fn set_active(&mut self, _active: bool) -> Result<(), HostError> {
        Ok(())
    }

    fn focus(&mut self, _direction: &str) -> Result<(), HostError> {
        Ok(())
    }

    fn send_bridge_response(&mut self, payload: &Value) -> Result<(), HostError> {
        self.counters
            .lock()
            .unwrap()
            .bridge_messages
            .push(payload.clone());
        Ok(())
    }

    fn suspend_and_release(&mut self) {
        self.counters.lock().unwrap().suspended += 1;
    }

    fn close(&mut self) {
        self.counters.lock().unwrap().closed += 1;
    }
}

#[derive(Clone, Default)]
struct FakeBackendFactory {
    counters: Arc<Mutex<BackendCounters>>,
    configs: Arc<Mutex<Vec<BackendLaunchConfig>>>,
}

impl WebBackendFactory for FakeBackendFactory {
    fn create(&self, config: BackendLaunchConfig) -> Result<Box<dyn WebBackend>, HostError> {
        self.counters.lock().unwrap().created += 1;
        self.configs.lock().unwrap().push(config);
        Ok(Box::new(FakeBackend {
            counters: Arc::clone(&self.counters),
        }))
    }
}

#[derive(Clone, Default)]
struct FakeExternalLauncher {
    opened: Arc<Mutex<Vec<String>>>,
}

impl ExternalUrlLauncher for FakeExternalLauncher {
    fn open(&self, url: &Url) -> Result<(), HostError> {
        self.opened.lock().unwrap().push(url.as_str().to_owned());
        Ok(())
    }
}

struct FakeCloudLoginHost {
    response: Option<CloudAuthorizationResult>,
}

impl CloudLoginHost for FakeCloudLoginHost {
    fn authorize(
        &self,
        _provider: CloudProvider,
    ) -> Result<Option<CloudAuthorizationResult>, HostError> {
        Ok(self.response.clone())
    }
}

struct FakeProbe {
    alive: Arc<AtomicBool>,
}

impl ProcessProbe for FakeProbe {
    fn is_alive(&self, _pid: u32) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// CLI tests
// ---------------------------------------------------------------------------

#[test]
fn cli_parses_surface_and_defaults_allowed_origin_to_source() {
    let pid = non_self_pid();
    let cmd = parse_cli_args([
        "--tool",
        "example.panel",
        "--source",
        "https://example.test:8443/panel/index.html",
        "--parent-pid",
        pid.as_str(),
    ])
    .expect("valid CLI");

    let CliCommand::Surface(args) = cmd else {
        panic!("expected surface command");
    };
    assert_eq!(args.tool_id, "example.panel");
    assert_eq!(
        args.origin_policy.allowed_origin_strings(),
        vec!["https://example.test:8443/"]
    );
    assert_eq!(args.surface_kind, SurfaceKind::ToolSurface);
    assert!(!args.allow_external_fallback);
    assert_eq!(args.privileges, WebPrivileges::none());
    assert_eq!(args.idle_suspend_after, DEFAULT_IDLE_SUSPEND_AFTER);
    assert!(!args.pinned);
}

#[test]
fn cli_parses_cloud_login_and_rejects_invalid_combinations() {
    assert_eq!(
        parse_cli_args(["--cloud-login", "quark"]).unwrap(),
        CliCommand::CloudLogin(CloudProvider::Quark)
    );
    assert_eq!(
        parse_cli_args(["--cloud-login", "baidu"]).unwrap(),
        CliCommand::CloudLogin(CloudProvider::Baidu)
    );
    assert!(parse_cli_args(["--cloud-login", "dropbox"]).is_err());
    assert!(parse_cli_args(["--cloud-login", "quark", "--allow-privilege", "bridge"]).is_err());
    assert!(parse_cli_args(["--help"]).unwrap() == CliCommand::Help);
    assert!(parse_cli_args(["--version"]).unwrap() == CliCommand::Version);
}

#[test]
fn cli_enforces_origin_privilege_and_quick_panel_fallback_rules() {
    let pid = non_self_pid();

    // External fallback rejected on regular tool surfaces.
    assert!(
        parse_cli_args([
            "--tool",
            "regular.tool",
            "--source",
            "https://example.test/",
            "--parent-pid",
            pid.as_str(),
            "--allow-external-fallback",
        ])
        .is_err()
    );

    // External fallback allowed on quick panels.
    let quick = parse_cli_args([
        "--tool",
        "custom.dash",
        "--source",
        "https://example.test/",
        "--parent-pid",
        pid.as_str(),
        "--quick-panel",
        "--allow-external-fallback",
        "--allow-privilege",
        "bridge",
        "--idle-suspend-secs",
        "90",
        "--pinned",
    ])
    .expect("valid quick panel CLI");
    let CliCommand::Surface(args) = quick else {
        panic!("expected surface");
    };
    assert_eq!(args.surface_kind, SurfaceKind::QuickPanel);
    assert!(args.allow_external_fallback);
    assert!(args.privileges.bridge);
    assert!(!args.privileges.camera);
    assert_eq!(args.idle_suspend_after, Duration::from_secs(90));
    assert!(args.pinned);

    // hostObjects is permanently forbidden.
    assert!(
        parse_cli_args([
            "--tool",
            "t",
            "--source",
            "https://example.test/",
            "--parent-pid",
            pid.as_str(),
            "--allow-privilege",
            "host-objects",
        ])
        .is_err()
    );

    // Source outside explicit allowed-origin is rejected.
    assert!(
        parse_cli_args([
            "--tool",
            "t",
            "--source",
            "https://evil.example/",
            "--allowed-origin",
            "https://trusted.example/",
            "--parent-pid",
            pid.as_str(),
        ])
        .is_err()
    );

    // Self PID and zero PID rejected.
    let self_pid = std::process::id().to_string();
    assert!(
        parse_cli_args([
            "--tool",
            "t",
            "--source",
            "https://example.test/",
            "--parent-pid",
            self_pid.as_str(),
        ])
        .is_err()
    );
    assert!(
        parse_cli_args([
            "--tool",
            "t",
            "--source",
            "https://example.test/",
            "--parent-pid",
            "0",
        ])
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// Origin, privileges, and privacy boundary tests
// ---------------------------------------------------------------------------

#[test]
fn origin_policy_normalizes_and_blocks_spoofed_sources() {
    let source = Url::parse("https://panel.example.test:443/app/index.html").unwrap();
    let extra = Url::parse("https://api.example.test/v1/").unwrap();
    let policy = OriginPolicy::normalize_with_source(&source, &[extra]).unwrap();

    assert_eq!(
        policy.allowed_origin_strings(),
        vec!["https://panel.example.test/", "https://api.example.test/"]
    );
    assert!(policy.is_bridge_origin_allowed(&Url::parse("HTTPS://PANEL.EXAMPLE.TEST/other").unwrap()));
    assert!(!policy.is_bridge_origin_allowed(&Url::parse("http://panel.example.test/").unwrap()));
    assert!(!policy.is_bridge_origin_allowed(&Url::parse("https://panel.example.test:8443/").unwrap()));
    assert!(!policy.is_bridge_origin_allowed(&Url::parse("https://panel.example.test.evil.example/").unwrap()));
    assert!(!policy.is_navigation_allowed(&Url::parse("https://user:pass@panel.example.test/").unwrap(), true));

    // Manual navigation relaxes http/https only, never the bridge allowlist.
    let other_http = Url::parse("https://docs.example.test/").unwrap();
    assert!(!policy.is_navigation_allowed(&other_http, false));
    assert!(policy.is_navigation_allowed(&other_http, true));
    assert!(!policy.is_bridge_origin_allowed(&other_http));

    assert!(parse_supported_web_uri("ftp://example.test/panel").is_err());
    assert!(parse_supported_web_uri("https://user:secret@example.test/panel").is_err());
    assert!(parse_supported_web_uri("relative/panel").is_err());
    assert!(policy.build_csp().contains("object-src 'none'"));
}

#[test]
fn file_origin_enforces_directory_boundary() {
    let root = TempDir::new("mpt-web-file-origin");
    let app_dir = root.path().join("app");
    let evil_dir = root.path().join("app-evil");
    fs::create_dir_all(&app_dir).unwrap();
    fs::create_dir_all(&evil_dir).unwrap();
    let index = app_dir.join("index.html");
    let sibling = app_dir.join("sub").join("page.html");
    let evil = evil_dir.join("index.html");

    let origin = NormalizedOrigin::from_url(&Url::from_file_path(&index).unwrap()).unwrap();
    let policy = OriginPolicy::from_explicit_origins(vec![origin]).unwrap();

    assert!(policy.is_bridge_origin_allowed(&Url::from_file_path(&index).unwrap()));
    assert!(policy.is_bridge_origin_allowed(&Url::from_file_path(&sibling).unwrap()));
    assert!(!policy.is_bridge_origin_allowed(&Url::from_file_path(&evil).unwrap()));
    assert!(!policy.is_navigation_allowed(&Url::from_file_path(&evil).unwrap(), true));
}

#[test]
fn privileges_are_opt_in_and_cloud_login_strips_everything() {
    let none = WebPrivileges::none();
    assert!(!none.has_any());
    assert!(!none.host_objects_allowed());
    assert!(!none.permission_allowed(WebPermission::Camera));
    assert!(!none.permission_allowed(WebPermission::Microphone));
    assert!(!none.permission_allowed(WebPermission::Geolocation));
    assert!(!none.permission_allowed(WebPermission::Notifications));
    assert!(!none.permission_allowed(WebPermission::ClipboardRead));

    let mut custom = WebPrivileges::none();
    custom.grant_by_name("camera").unwrap();
    custom.grant_by_name("bridge").unwrap();
    assert!(custom.permission_allowed(WebPermission::Camera));
    assert!(!custom.permission_allowed(WebPermission::Microphone));
    assert!(custom.bridge);
    assert!(!custom.host_objects_allowed());
    assert!(custom.grant_by_name("hostObjects").is_err());

    let cloud_effective = custom.effective_for(SurfaceKind::CloudLogin);
    assert_eq!(cloud_effective, WebPrivileges::none());
}

#[test]
fn tool_id_and_privacy_boundary_block_traversal() {
    assert!(is_supported_tool_id("custom.my-panel_1"));
    assert!(!is_supported_tool_id(""));
    assert!(!is_supported_tool_id("../escape"));
    assert!(!is_supported_tool_id("a..b"));
    assert!(!is_supported_tool_id(".hidden"));
    assert!(!is_supported_tool_id(&"a".repeat(81)));

    let root = TempDir::new("mpt-web-privacy");
    let p1 = PrivacyBoundary::for_tool(root.path(), "WebView2", "tool-a", SurfaceKind::ToolSurface)
        .unwrap();
    let p2 = PrivacyBoundary::for_tool(root.path(), "WebView2", "tool-b", SurfaceKind::ToolSurface)
        .unwrap();
    assert_ne!(p1.persistent_profile_dir, p2.persistent_profile_dir);
    assert!(p1.persistent_profile_dir.as_ref().unwrap().starts_with(root.path()));
    assert!(!p1.non_persistent_store);

    let cloud = PrivacyBoundary::for_cloud_login();
    assert!(cloud.non_persistent_store);
    assert!(cloud.persistent_profile_dir.is_none());
}

// ---------------------------------------------------------------------------
// Secret redaction tests
// ---------------------------------------------------------------------------

#[test]
fn redactor_masks_tokens_cookies_json_and_pairing_links() {
    let raw = "refresh_token=super-secret-rt; Authorization: Bearer tok_12345; \
               __puus=quark_cookie_val; {\"adminPassword\":\"p@ss\",\"Credential\":\"c123\"} \
               url=https://api.oplist.org/#eyJ0b2tlbiI6ImFiYyJ9 mpt://pair/abc_123";
    let safe = redact_secrets(raw);
    for secret in ["super-secret-rt", "tok_12345", "quark_cookie_val", "p@ss", "c123", "eyJ0b2tlbiI6ImFiYyJ9", "abc_123"] {
        assert!(!safe.contains(secret), "leaked {secret} in {safe}");
    }
    assert!(safe.contains("mpt://connection/****"));
    assert!(safe.contains("Bearer ****"));

    // Quoted key=value secrets.
    let quoted = redact_secrets("token=\"secret-q\" password='pw-q'");
    assert!(!quoted.contains("secret-q"));
    assert!(!quoted.contains("pw-q"));

    // URL scheme separator must not panic or corrupt non-secret text.
    let scheme_text = redact_secrets("token://example.test/ok");
    assert_eq!(scheme_text, "token://example.test/ok");

    assert_eq!(
        sanitize_url_for_log("https://user:pw@example.test:8443/path?token=xyz#frag"),
        "https://example.test:8443/path"
    );
    assert_eq!(
        sanitize_url_for_log("file:///tmp/secret/index.html"),
        "file:///<redacted-path>"
    );

    let failure = create_bridge_failure(
        r#"{"id":"req-9","type":"auth.get"}"#,
        "failed with password=topsecret",
    );
    assert!(!failure.contains("topsecret"));
    assert!(failure.contains("req-9"));
    assert!(failure.contains("auth.get.result"));
}

// ---------------------------------------------------------------------------
// Cloud authorization parity tests
// ---------------------------------------------------------------------------

#[test]
fn baidu_callback_matches_legacy_contract_strictly() {
    let valid = format!("https://api.oplist.org/#{}", baidu_payload_fragment("baiduyun_go"));
    assert_eq!(
        baidu_refresh_token(&valid).as_deref(),
        Some("test-only-credential")
    );

    // Percent-encoded fragment also accepted.
    let encoded_frag = baidu_payload_fragment("baiduyun_go").replace('=', "%3D");
    assert_eq!(
        baidu_refresh_token(&format!("https://api.oplist.org/#{encoded_frag}")).as_deref(),
        Some("test-only-credential")
    );

    for bad_origin in [
        "http://api.oplist.org/",
        "https://api.oplist.org.evil.example/",
        "https://api.oplist.org:444/",
        "https://user@api.oplist.org/",
        "https://api.oplist.org/other",
    ] {
        let candidate = format!("{bad_origin}#{}", baidu_payload_fragment("baiduyun_go"));
        assert_eq!(baidu_refresh_token(&candidate), None, "must reject {bad_origin}");
    }

    let wrong_driver = format!("https://api.oplist.org/#{}", baidu_payload_fragment("quarkyun_go"));
    assert_eq!(baidu_refresh_token(&wrong_driver), None);

    for bad_payload in ["not-base64", "e30=", "bnVsbA==", "YWJj"] {
        assert_eq!(
            baidu_refresh_token(&format!("https://api.oplist.org/#{bad_payload}")),
            None
        );
    }

    // Navigation classifier intercepts callback without rendering it.
    match classify_cloud_navigation(CloudProvider::Baidu, &valid) {
        CloudNavigationAction::Complete(result) => {
            assert_eq!(result.provider_id(), "baidu");
            assert_eq!(result.credential_kind(), "refreshToken");
            assert_eq!(result.credential(), "test-only-credential");
            assert_eq!(
                format!("{result}"),
                "Cloud authorization: baidu, credential hidden"
            );
            assert!(!format!("{result:?}").contains("test-only-credential"));
        }
        other => panic!("unexpected action: {other:?}"),
    }
    assert_eq!(
        classify_cloud_navigation(CloudProvider::Quark, "http://pan.quark.cn/"),
        CloudNavigationAction::Cancel
    );
}

#[test]
fn cloud_stdout_wire_format_and_openlist_validation_match_legacy() {
    let result = CloudAuthorizationResult::new(CloudProvider::Quark, "__puus=secret-cookie".into())
        .unwrap();
    let json_line = result.to_stdout_json().unwrap();
    let parsed: Value = serde_json::from_str(&json_line).unwrap();
    assert_eq!(parsed["ProviderId"], "quark");
    assert_eq!(parsed["CredentialKind"], "cookie");
    assert_eq!(parsed["Credential"], "__puus=secret-cookie");

    assert_eq!(
        parse_cloud_login_stdout(CloudProvider::Quark, "null").unwrap(),
        None
    );
    assert_eq!(
        parse_cloud_login_stdout(CloudProvider::Quark, &json_line)
            .unwrap()
            .unwrap()
            .credential(),
        "__puus=secret-cookie"
    );
    assert!(parse_cloud_login_stdout(CloudProvider::Baidu, &json_line).is_err());

    let cookies_ok = vec![
        ("a".to_owned(), "1".to_owned()),
        ("__puus".to_owned(), "tok123".to_owned()),
    ];
    assert_eq!(
        extract_quark_cookie(&cookies_ok).as_deref(),
        Some("a=1; __puus=tok123")
    );
    assert_eq!(extract_quark_cookie(&[("a".into(), "1".into())]), None);
    assert_eq!(
        extract_quark_cookie(&[("__puus".into(), "bad\r\nInject: 1".into())]),
        None
    );

    let openlist = json!({
        "text": "https://openapi.baidu.com/oauth/2.0/authorize?client_id=test&qrcode=0"
    })
    .to_string();
    let login_url = parse_baidu_login_url_from_openlist(openlist.as_bytes()).unwrap();
    assert_eq!(login_url.host_str(), Some("openapi.baidu.com"));
    assert_eq!(
        login_url
            .query_pairs()
            .find(|(k, _)| k == "qrcode")
            .map(|(_, v)| v.into_owned())
            .as_deref(),
        Some("1")
    );

    let evil_openlist = json!({ "text": "https://evil.example/oauth" }).to_string();
    assert!(parse_baidu_login_url_from_openlist(evil_openlist.as_bytes()).is_err());

    let seeds = CloudProvider::Baidu.initial_cookies();
    assert_eq!(seeds.len(), 2);
    assert!(seeds.iter().all(|c| c.secure && c.domain == "api.oplist.org"));
}

#[test]
fn ephemeral_profile_is_removed_on_drop() {
    let root = TempDir::new("mpt-web-ephemeral");
    let created_path = {
        let guard = EphemeralProfileGuard::create_under(root.path()).unwrap();
        let path = guard.path().to_path_buf();
        assert!(path.exists());
        assert!(path.starts_with(root.path().join("CloudLogin")));
        fs::write(path.join("dummy"), b"data").unwrap();
        path
    };
    assert!(!created_path.exists());
}

// ---------------------------------------------------------------------------
// Protocol & shortcut tests
// ---------------------------------------------------------------------------

#[test]
fn protocol_validates_frames_pid_version_and_shortcuts() {
    let pid = 9142;
    let state_frame = format!(
        r#"{{"type":"state","state":"ready","message":"ok","phase":"surface-visible","pid":{pid},"protocolVersion":{PROTOCOL_VERSION}}}"#
    );
    let parsed = HostEvent::parse_and_validate(&state_frame, pid).unwrap();
    assert!(matches!(
        parsed.payload,
        HostEventPayload::State {
            state: SurfaceState::Ready,
            ..
        }
    ));
    assert!(HostEvent::parse_and_validate(&state_frame, pid + 1).is_err());

    let bad_ver = state_frame.replace("\"protocolVersion\":1", "\"protocolVersion\":2");
    assert!(HostEvent::parse_and_validate(&bad_ver, pid).is_err());

    let suspended = HostEvent::state(pid, SurfaceState::Suspended, "idle", "idle-suspended");
    let mut buf = Vec::new();
    suspended.write_line(&mut buf).unwrap();
    let round_trip = HostEvent::parse_and_validate(std::str::from_utf8(&buf).unwrap().trim(), pid).unwrap();
    assert!(matches!(
        round_trip.payload,
        HostEventPayload::State {
            state: SurfaceState::Suspended,
            ..
        }
    ));

    let shortcut_frame = format!(
        r#"{{"type":"shortcut","gesture":"Ctrl+Shift+P","pid":{pid},"protocolVersion":1}}"#
    );
    assert!(HostEvent::parse_and_validate(&shortcut_frame, pid).is_ok());

    let focus_frame = format!(
        r#"{{"type":"focusMove","direction":"previous","pid":{pid},"protocolVersion":1}}"#
    );
    assert!(HostEvent::parse_and_validate(&focus_frame, pid).is_ok());

    let bridge_frame = format!(
        r#"{{"type":"bridgeRequest","payload":{{"id":"r1","type":"ping"}},"pid":{pid},"protocolVersion":1}}"#
    );
    assert!(HostEvent::parse_and_validate(&bridge_frame, pid).is_ok());

    // Oversized frame rejected.
    let mut oversized = vec![b'x'; MAXIMUM_FRAME_LENGTH + 1];
    oversized.push(b'\n');
    let mut cursor = Cursor::new(oversized);
    assert!(read_bounded_frame(&mut cursor).is_err());

    // CRLF bounded frame read.
    let mut crlf = Cursor::new(b"{\"type\":\"reload\"}\r\n".to_vec());
    let line = read_bounded_frame(&mut crlf).unwrap().unwrap();
    assert_eq!(HostCommand::parse_line(&line), Some(HostCommand::Reload));
    assert_eq!(read_bounded_frame(&mut crlf).unwrap(), None);

    // Shortcut messages & config.
    let legacy = WebShortcutMessage::parse("Ctrl+K").unwrap();
    assert_eq!(legacy.gesture, "Ctrl+K");
    assert!(legacy.text_input);

    let env = WebShortcutMessage::parse(r#"{"gesture":"Ctrl+K","textInput":false}"#).unwrap();
    assert!(!env.text_input);
    assert!(WebShortcutMessage::parse(&"A".repeat(40)).is_none());

    let cfg = WebShortcutConfiguration::new(vec![WebShortcutBinding {
        gesture: "Ctrl+K".into(),
        allow_in_text_input: false,
    }]);
    assert!(cfg.to_json().contains("shortcut-bindings"));

    let policy = OriginPolicy::normalize_with_source(
        &Url::parse("https://panel.example.test/").unwrap(),
        &[],
    )
    .unwrap();
    let script = build_document_start_script(&policy, false);
    assert!(script.contains("const bridgeEnabled = false;"));
    assert!(script.contains("https://panel.example.test/"));
}

// ---------------------------------------------------------------------------
// Quick panel & external fallback tests
// ---------------------------------------------------------------------------

#[test]
fn quick_panel_defaults_and_external_fallback_policy() {
    assert_eq!(derive_tool_id_from_file_name("grafana"), "custom.grafana");
    assert_eq!(derive_tool_id_from_file_name("My Panel"), "custom.my-panel");
    assert_eq!(derive_tool_id_from_file_name("foo_bar v2"), "custom.foo-bar-v2");
    assert_eq!(derive_tool_id_from_file_name("--weird--"), "custom.weird");
    assert_eq!(derive_tool_id_from_file_name(""), "custom.panel");

    assert!(is_quick_panel_candidate(&json!({ "title": "P", "url": "http://127.0.0.1:1/" })));
    assert!(!is_quick_panel_candidate(&json!({ "url": "http://127.0.0.1:1/", "routes": [] })));
    assert!(!is_quick_panel_candidate(&json!({ "title": "No URL" })));

    let normalized = normalize_quick_panel(
        &json!({
            "title": "My Dashboard",
            "url": "http://192.168.1.42:8080",
            "homeCard": { "order": 100 }
        }),
        "my-dashboard",
        "my-dashboard.mpt.json",
    )
    .unwrap();
    assert_eq!(normalized["toolId"], "custom.my-dashboard");
    assert_eq!(normalized["type"], "web-surface");
    assert!(normalized.get("url").is_none());
    assert_eq!(normalized["homeCard"]["order"], 100);
    assert_eq!(normalized["homeCard"]["summary"], "Open My Dashboard");
    assert_eq!(normalized["routes"][0]["surface"]["openExternal"], true);

    assert!(normalize_quick_panel(
        &json!({ "title": "Bad", "url": "ftp://example.com" }),
        "bad",
        "bad.mpt.json"
    )
    .is_err());
    assert!(normalize_quick_panel(
        &json!({ "title": "Bad", "url": "http://127.0.0.1/", "toolId": "-invalid" }),
        "bad",
        "bad.mpt.json"
    )
    .is_err());

    let ok_url = Url::parse("https://panel.example.test/").unwrap();
    assert!(ExternalFallbackPolicy::evaluate(SurfaceKind::QuickPanel, true, &ok_url).is_ok());
    assert!(ExternalFallbackPolicy::evaluate(SurfaceKind::QuickPanel, false, &ok_url).is_err());
    assert!(ExternalFallbackPolicy::evaluate(SurfaceKind::ToolSurface, true, &ok_url).is_err());
    assert!(ExternalFallbackPolicy::evaluate(SurfaceKind::CloudLogin, true, &ok_url).is_err());
    assert!(
        ExternalFallbackPolicy::evaluate(
            SurfaceKind::QuickPanel,
            true,
            &Url::parse("file:///tmp/index.html").unwrap()
        )
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// Manager lifecycle & 60s idle suspend/release tests
// ---------------------------------------------------------------------------

#[test]
fn manager_suspends_at_60s_and_preserves_pinned_and_active_operations() {
    let root = TempDir::new("mpt-web-manager");
    let factory = FakeBackendFactory::default();
    let counters = Arc::clone(&factory.counters);
    let launcher = FakeExternalLauncher::default();
    let opened = Arc::clone(&launcher.opened);
    let clock = ManualClock::new();

    let mut mgr = mpt_web::WebHostManager::new(factory, launcher, clock.clone());

    let quick_req = SurfaceRequest::new_quick_panel(
        "custom.dash",
        "main",
        Url::parse("https://dash.example.test/").unwrap(),
        &[],
        true,
        root.path(),
        "WebView2",
    )
    .unwrap();
    let quick_key = quick_req.key.clone();

    let full_req = SurfaceRequest::new_tool_surface(
        "full.tool",
        "main",
        Url::parse("https://full.example.test/").unwrap(),
        &[],
        root.path(),
        "WebView2",
    )
    .unwrap();
    let full_key = full_req.key.clone();

    mgr.open(quick_req).unwrap();
    mgr.open(full_req).unwrap();
    assert_eq!(counters.lock().unwrap().created, 2);

    // Quick panel allows external fallback; full tool surface forbids it.
    mgr.open_external_fallback(&quick_key).unwrap();
    assert_eq!(
        *opened.lock().unwrap(),
        vec!["https://dash.example.test/".to_owned()]
    );
    assert!(mgr.open_external_fallback(&full_key).is_err());

    // Bridge response denied unless opted in.
    assert!(mgr.send_bridge_response(&quick_key, &json!({"ok": true})).is_err());

    // Hide quick panel -> idle timer starts at 60 seconds.
    mgr.set_active(&quick_key, false).unwrap();
    assert_eq!(mgr.next_idle_deadline(), Some(Duration::from_secs(60)));

    clock.advance(Duration::from_secs(59));
    assert!(mgr.sweep_idle().is_empty());
    assert!(mgr.get(&quick_key).unwrap().has_live_backend);

    // Activity resets the 60s countdown.
    mgr.record_activity(&quick_key).unwrap();
    clock.advance(Duration::from_secs(59));
    assert!(mgr.sweep_idle().is_empty());

    clock.advance(Duration::from_secs(1));
    assert_eq!(mgr.sweep_idle(), vec![quick_key.clone()]);
    let snap = mgr.get(&quick_key).unwrap();
    assert_eq!(snap.state, SurfaceState::Suspended);
    assert!(!snap.has_live_backend);
    assert_eq!(snap.suspend_count, 1);
    assert_eq!(counters.lock().unwrap().suspended, 1);

    // Reactivating resumes transparently.
    let resumed = mgr.set_active(&quick_key, true).unwrap();
    assert!(resumed.has_live_backend);
    assert_eq!(resumed.resume_count, 1);
    assert_eq!(counters.lock().unwrap().created, 3);

    // Pinned panel survives well past 60s even while hidden.
    mgr.set_pinned(&full_key, true).unwrap();
    mgr.set_active(&full_key, false).unwrap();
    clock.advance(Duration::from_secs(300));
    assert!(mgr.sweep_idle().is_empty());
    assert!(mgr.get(&full_key).unwrap().has_live_backend);
    assert!(mgr.suspend(&full_key).is_err());

    // Unpinning starts a fresh 60s window.
    mgr.set_pinned(&full_key, false).unwrap();
    clock.advance(Duration::from_secs(59));
    assert!(mgr.sweep_idle().is_empty());
    clock.advance(Duration::from_secs(1));
    assert_eq!(mgr.sweep_idle(), vec![full_key.clone()]);

    // Active operations also preserve a hidden unpinned instance.
    mgr.resume(&full_key).unwrap();
    mgr.set_operation_active(&full_key, "upload-1", true).unwrap();
    mgr.set_operation_active(&full_key, "upload-2", true).unwrap();
    clock.advance(Duration::from_secs(300));
    assert!(mgr.sweep_idle().is_empty());
    assert!(mgr.suspend(&full_key).is_err());

    // Ending one of two ops still preserves it.
    mgr.set_operation_active(&full_key, "upload-1", false).unwrap();
    clock.advance(Duration::from_secs(300));
    assert!(mgr.sweep_idle().is_empty());

    // Ending the last op starts a fresh 60s window.
    mgr.set_operation_active(&full_key, "upload-2", false).unwrap();
    clock.advance(Duration::from_secs(59));
    assert!(mgr.sweep_idle().is_empty());
    clock.advance(Duration::from_secs(1));
    assert_eq!(mgr.sweep_idle(), vec![full_key.clone()]);

    // Disallowed navigation rejected.
    assert!(mgr.navigate(&full_key, "https://evil.example/").is_err());

    // Cloud login integration through injected host validates result.
    let cloud_host = FakeCloudLoginHost {
        response: Some(
            CloudAuthorizationResult::new(CloudProvider::Baidu, "rt-test".into()).unwrap(),
        ),
    };
    let auth = mgr.authorize_cloud(&cloud_host, CloudProvider::Baidu).unwrap().unwrap();
    assert_eq!(auth.credential_kind(), "refreshToken");
    assert!(mgr.authorize_cloud(&cloud_host, CloudProvider::Quark).is_err());

    // Close all cleans up live backends.
    mgr.close_all();
    assert_eq!(counters.lock().unwrap().closed, 1);
    assert!(mgr.get(&InstanceKey::new("custom.dash", "main").unwrap()).is_none());
}

// ---------------------------------------------------------------------------
// Lifecycle watcher tests
// ---------------------------------------------------------------------------

#[test]
fn parent_watcher_fires_only_when_parent_exits() {
    assert!(validate_parent_pid(0).is_err());
    assert!(validate_parent_pid(std::process::id()).is_err());

    let alive = Arc::new(AtomicBool::new(true));
    let fired = Arc::new(AtomicBool::new(false));
    let fired_cb = Arc::clone(&fired);
    let pid = non_self_pid().parse::<u32>().unwrap();

    let mut watcher = ParentWatcher::start_with_probe(
        pid,
        FakeProbe {
            alive: Arc::clone(&alive),
        },
        Duration::from_millis(5),
        move || fired_cb.store(true, Ordering::SeqCst),
    )
    .unwrap();

    std::thread::sleep(Duration::from_millis(20));
    assert!(!fired.load(Ordering::SeqCst));
    watcher.stop();
    assert!(!fired.load(Ordering::SeqCst));

    let fired2 = Arc::new(AtomicBool::new(false));
    let fired2_cb = Arc::clone(&fired2);
    let watcher2 = ParentWatcher::start_with_probe(
        pid,
        FakeProbe {
            alive: Arc::clone(&alive),
        },
        Duration::from_millis(5),
        move || fired2_cb.store(true, Ordering::SeqCst),
    )
    .unwrap();
    alive.store(false, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !fired2.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(fired2.load(Ordering::SeqCst));
    drop(watcher2);
}

#[test]
fn child_tree_guard_terminates_spawned_child_process() {
    #[cfg(unix)]
    let mut cmd = {
        let mut c = std::process::Command::new("/bin/sleep");
        c.arg("30");
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("ping");
        c.args(["-n", "30", "127.0.0.1"]);
        c.stdout(std::process::Stdio::null());
        c.stderr(std::process::Stdio::null());
        c
    };

    let mut guard = mpt_web::ChildTreeGuard::spawn(&mut cmd).expect("spawn child tree");
    assert!(guard.try_wait().unwrap().is_none());
    guard.terminate_tree();
    assert!(!mpt_web::SystemProcessProbe.is_alive(guard.pid()));
}
