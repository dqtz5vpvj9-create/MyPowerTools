//! Deterministic offline integration tests for `mpt-quality`.
//!
//! Uses isolated temporary directories only. Never deploys, kills, persists,
//! touches user home directories, or launches installed MyPowerTools apps.

use mpt_quality::audit::{AuditOptions, ReleaseLayout, audit_release, inspect_binary_header};
use mpt_quality::budget::BudgetPolicy;
use mpt_quality::cli::{ExitCode, parse_args};
use mpt_quality::compare::{ComparePolicy, compare_reports};
use mpt_quality::gate::{CheckStatus, GateInputs, GateProfile, evaluate_gate};
use mpt_quality::hooks::{
    NavHookPolicy, NavSample, SoakPolicy, analyze_nav_samples, analyze_soak_file,
    append_soak_checkpoint, write_soak_plan,
};
use mpt_quality::json::{JsonObj, JsonValue};
use mpt_quality::model::{
    ALLOWLISTED_RUST_SIDECARS, EvidenceSource, MACOS_INSTALLER_REQUIRED_BINARIES,
    MACOS_REQUIRED_BINARIES, MIB, OFFICIAL_BINARIES, Platform, ProcessCategory, ProcessSample,
    Scenario, SnapshotError, SnapshotErrorAcceptance, SnapshotErrorKind, TreeSnapshot,
    WINDOWS_REQUIRED_BINARIES,
};
use mpt_quality::process_tree::{
    MeasureOptions, SelectionConfig, classify_process, evaluate_measurement_series,
    evaluate_snapshot, select_process_tree,
};
use mpt_quality::sha256::sha256_hex;
use mpt_quality::workspace::check_workspace;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mpt-quality-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn make_process(
    pid: u32,
    ppid: u32,
    name: &str,
    exe_path: &str,
    private_bytes: Option<u64>,
    resident_bytes: Option<u64>,
    user_cpu: Option<f64>,
    kernel_cpu: Option<f64>,
    start_token: Option<u64>,
) -> ProcessSample {
    ProcessSample {
        pid,
        parent_pid: ppid,
        name: name.to_owned(),
        exe_path: exe_path.to_owned(),
        start_token,
        exiting: false,
        private_commit_bytes: private_bytes,
        resident_bytes,
        user_cpu_seconds: user_cpu,
        kernel_cpu_seconds: kernel_cpu,
        child_user_cpu_seconds: Some(0.0),
        child_kernel_cpu_seconds: Some(0.0),
        child_elapsed_tokens: Some(0),
        interrupt_wakeups: Some(0),
        package_idle_wakeups: Some(0),
        child_interrupt_wakeups: Some(0),
        child_package_idle_wakeups: Some(0),
        handle_count: Some(120),
    }
}

fn make_snapshot(
    ts: f64,
    platform: Platform,
    source: EvidenceSource,
    procs: Vec<ProcessSample>,
    errors: Vec<SnapshotError>,
) -> TreeSnapshot {
    let mut map = BTreeMap::new();
    for p in procs {
        map.insert(p.pid, p);
    }
    TreeSnapshot {
        timestamp_secs: ts,
        captured_at: "2026-12-26T00:00:00Z".to_owned(),
        platform,
        architecture: "x86_64".to_owned(),
        os_version: "test-os".to_owned(),
        source,
        processes: map,
        errors,
    }
}

fn build_pe64(subsystem: u16, clr_rva: u32, clr_size: u32, extra_payload: &[u8]) -> Vec<u8> {
    let pe_off = 0x80usize;
    let opt_size = 240usize;
    let total = (pe_off + 4 + 20 + opt_size).max(0x200) + extra_payload.len();
    let mut buf = vec![0u8; total];
    buf[0] = b'M';
    buf[1] = b'Z';
    buf[0x3c..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
    buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
    let coff = pe_off + 4;
    buf[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes()); // x86_64
    buf[coff + 16..coff + 18].copy_from_slice(&(opt_size as u16).to_le_bytes());
    let opt = coff + 20;
    buf[opt..opt + 2].copy_from_slice(&0x020bu16.to_le_bytes()); // PE32+
    buf[opt + 68..opt + 70].copy_from_slice(&subsystem.to_le_bytes());
    buf[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
    let clr_off = opt + 112 + 14 * 8;
    buf[clr_off..clr_off + 4].copy_from_slice(&clr_rva.to_le_bytes());
    buf[clr_off + 4..clr_off + 8].copy_from_slice(&clr_size.to_le_bytes());
    let tail_start = (pe_off + 4 + 20 + opt_size).max(0x200);
    buf[tail_start..tail_start + extra_payload.len()].copy_from_slice(extra_payload);
    buf
}

fn build_macho64_arm64() -> Vec<u8> {
    let mut buf = vec![0u8; 64];
    buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
    buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
    buf
}

fn build_elf64_x86_64() -> Vec<u8> {
    let mut buf = vec![0u8; 64];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[18..20].copy_from_slice(&0x3eu16.to_le_bytes());
    buf
}

fn run_cli_bin(args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mpt-quality"));
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.output().expect("execute mpt-quality binary")
}

#[test]
fn classifies_official_binaries_webview_and_third_party() {
    assert_eq!(
        classify_process(&make_process(1, 0, "MyPowerTools.exe", "", None, None, None, None, None)),
        ProcessCategory::Shell
    );
    for bg in [
        "mpt-core",
        "mpt.exe",
        "mpt-transfer-mcp",
        "mpt-broker.exe",
        "mpt-remap",
        "mpt-capture.exe",
        "mpt-maintenance.exe",
        "mpt-updater",
    ] {
        assert_eq!(
            classify_process(&make_process(2, 1, bg, "", None, None, None, None, None)),
            ProcessCategory::Background,
            "expected Background for {bg}"
        );
    }
    for wv in ["mpt-web.exe", "msedgewebview2.exe", "com.apple.WebKit.WebContent"] {
        assert_eq!(
            classify_process(&make_process(3, 1, wv, "", None, None, None, None, None)),
            ProcessCategory::WebView,
            "expected WebView for {wv}"
        );
    }
    assert_eq!(
        classify_process(&make_process(4, 2, "adb.exe", "", None, None, None, None, None)),
        ProcessCategory::ThirdParty
    );

    assert!(OFFICIAL_BINARIES.contains(&"mpt-capture"));
    assert!(OFFICIAL_BINARIES.contains(&"mpt-maintenance"));
    assert_eq!(OFFICIAL_BINARIES.len(), 10);
    assert_eq!(WINDOWS_REQUIRED_BINARIES.len(), 10);
    assert!(WINDOWS_REQUIRED_BINARIES.contains(&"mpt-capture"));
    assert!(WINDOWS_REQUIRED_BINARIES.contains(&"mpt-maintenance"));
    assert_eq!(MACOS_REQUIRED_BINARIES.len(), 6);
    assert!(!MACOS_REQUIRED_BINARIES.contains(&"mpt-broker"));
    assert!(!MACOS_REQUIRED_BINARIES.contains(&"mpt-remap"));
    assert!(!MACOS_REQUIRED_BINARIES.contains(&"mpt-maintenance"));
    assert_eq!(
        MACOS_INSTALLER_REQUIRED_BINARIES,
        &["mpt-installer-mac", "mpt-updater"]
    );
    assert!(ALLOWLISTED_RUST_SIDECARS.contains(&"mpt-capture"));
}

#[test]
fn expands_full_descendant_tree_and_ignores_unrelated_processes() {
    let mut all = BTreeMap::new();
    all.insert(10, make_process(10, 1, "mpt-core.exe", r"C:\mpt\mpt-core.exe", Some(1), Some(1), Some(0.0), Some(0.0), Some(1)));
    all.insert(11, make_process(11, 10, "MyPowerTools.exe", r"C:\mpt\MyPowerTools.exe", Some(1), Some(1), Some(0.0), Some(0.0), Some(1)));
    all.insert(12, make_process(12, 11, "msedgewebview2.exe", r"C:\edge\msedgewebview2.exe", Some(1), Some(1), Some(0.0), Some(0.0), Some(1)));
    all.insert(13, make_process(13, 10, "helper-tool.exe", r"C:\tools\helper-tool.exe", Some(1), Some(1), Some(0.0), Some(0.0), Some(1)));
    all.insert(99, make_process(99, 1, "explorer.exe", r"C:\Windows\explorer.exe", Some(1), Some(1), Some(0.0), Some(0.0), Some(1)));

    let selected = select_process_tree(&all, &SelectionConfig::default(), Platform::Windows);
    let pids: Vec<u32> = selected.keys().copied().collect();
    assert_eq!(pids, vec![10, 11, 12, 13]);
}

#[test]
fn enforces_exact_memory_cpu_and_mac_120s_budgets() {
    // Pass at exact release boundary: shell=60 MiB/0.1%, bg=100 MiB/0.9%, total=160 MiB/1.0%, 120s.
    let s0 = make_snapshot(
        0.0,
        Platform::MacOs,
        EvidenceSource::LiveOs,
        vec![
            make_process(1, 0, "mpt-core", "/App/mpt-core", Some(100 * MIB), Some(120 * MIB), Some(1.0), Some(1.0), Some(10)),
            make_process(2, 1, "MyPowerTools", "/App/MyPowerTools", Some(60 * MIB), Some(80 * MIB), Some(0.5), Some(0.5), Some(20)),
            make_process(3, 2, "mpt-web", "/App/mpt-web", Some(45 * MIB), Some(70 * MIB), Some(0.0), Some(0.0), Some(30)),
            make_process(4, 1, "adb", "/opt/adb", Some(12 * MIB), Some(18 * MIB), Some(0.0), Some(0.0), Some(40)),
        ],
        vec![],
    );
    let s1 = make_snapshot(
        120.0,
        Platform::MacOs,
        EvidenceSource::LiveOs,
        vec![
            // 1.08s user+kernel over 120s = 0.9% core; shell 0.12s over 120s = 0.1% core => total 1.0% core.
            make_process(1, 0, "mpt-core", "/App/mpt-core", Some(100 * MIB), Some(120 * MIB), Some(1.60), Some(1.48), Some(10)),
            make_process(2, 1, "MyPowerTools", "/App/MyPowerTools", Some(60 * MIB), Some(80 * MIB), Some(0.58), Some(0.54), Some(20)),
            make_process(3, 2, "mpt-web", "/App/mpt-web", Some(45 * MIB), Some(70 * MIB), Some(0.0), Some(0.0), Some(30)),
            make_process(4, 1, "adb", "/opt/adb", Some(12 * MIB), Some(18 * MIB), Some(0.0), Some(0.0), Some(40)),
        ],
        vec![],
    );
    let opts = MeasureOptions {
        scenario: Scenario::ShellVisible,
        warmup_secs: 60.0,
        ..MeasureOptions::default()
    };
    let report = evaluate_measurement_series(&[s0.clone(), s1.clone()], &opts).expect("eval");
    assert!(report.passed, "expected pass, got issues={:?}", report.issues);
    assert!(report.qualifies_for_release);
    assert_eq!(report.desktop_private_commit_bytes, Some(160 * MIB));
    assert_eq!(report.desktop_resident_bytes, Some(200 * MIB));
    assert_eq!(report.buckets[&ProcessCategory::WebView].private_commit_bytes, Some(45 * MIB));
    assert_eq!(report.buckets[&ProcessCategory::ThirdParty].private_commit_bytes, Some(12 * MIB));
    assert!(!report.warnings.is_empty(), "resident > private limit should warn");

    // Enabling enforce_resident must fail when resident exceeds 60/100/160 MiB.
    let mut strict_res = opts.clone();
    strict_res.budget.enforce_resident = true;
    let res_fail = evaluate_measurement_series(&[s0.clone(), s1.clone()], &strict_res).expect("eval");
    assert!(!res_fail.passed);

    // 1 byte over shell budget fails.
    let mut s1_over = s1.clone();
    s1_over.processes.get_mut(&2).unwrap().private_commit_bytes = Some(60 * MIB + 1);
    let over = evaluate_measurement_series(&[s0.clone(), s1_over], &opts).expect("eval");
    assert!(!over.passed);
    assert!(over.issues.iter().any(|i| i.contains("shell private memory")));

    // 119s on macOS fails release qualification.
    let mut s1_short = s1.clone();
    s1_short.timestamp_secs = 119.0;
    let short = evaluate_measurement_series(&[s0, s1_short], &opts).expect("eval");
    assert!(!short.passed);
    assert!(!short.qualifies_for_release);
}

#[test]
fn shell_closed_forbids_shell_and_detects_pid_reuse_and_reaped_children() {
    let s0 = make_snapshot(
        0.0,
        Platform::MacOs,
        EvidenceSource::LiveOs,
        vec![
            make_process(1, 0, "mpt-core", "/App/mpt-core", Some(40 * MIB), Some(50 * MIB), Some(0.0), Some(0.0), Some(100)),
            make_process(2, 1, "MyPowerTools", "/App/MyPowerTools", Some(30 * MIB), Some(40 * MIB), Some(0.0), Some(0.0), Some(200)),
        ],
        vec![],
    );
    let s1 = make_snapshot(
        120.0,
        Platform::MacOs,
        EvidenceSource::LiveOs,
        vec![
            make_process(1, 0, "mpt-core", "/App/mpt-core", Some(40 * MIB), Some(50 * MIB), Some(0.0), Some(0.0), Some(100)),
            make_process(2, 1, "MyPowerTools", "/App/MyPowerTools", Some(30 * MIB), Some(40 * MIB), Some(0.0), Some(0.0), Some(201)),
        ],
        vec![],
    );
    let opts = MeasureOptions {
        scenario: Scenario::ShellClosed,
        warmup_secs: 60.0,
        ..MeasureOptions::default()
    };
    let rep = evaluate_measurement_series(&[s0, s1], &opts).expect("eval");
    assert!(!rep.passed);
    assert!(rep.process_churn);
    assert!(rep.issues.iter().any(|i| i.contains("forbidden binary 'mypowertools'")));
    assert!(rep.unresolved_errors.iter().any(|e| e.kind == SnapshotErrorKind::PidReused));

    // Reaped child CPU pushes total CPU over 1.0% even when resident CPU is 0%.
    let r0 = make_snapshot(
        0.0,
        Platform::MacOs,
        EvidenceSource::LiveOs,
        vec![make_process(1, 0, "mpt-core", "/App/mpt-core", Some(40 * MIB), Some(50 * MIB), Some(0.0), Some(0.0), Some(100))],
        vec![],
    );
    let mut r1 = r0.clone();
    r1.timestamp_secs = 120.0;
    let p = r1.processes.get_mut(&1).unwrap();
    p.child_user_cpu_seconds = Some(1.5); // 1.5s / 120s = 1.25% > 1.0%
    let rep2 = evaluate_measurement_series(&[r0, r1], &opts).expect("eval");
    assert!(!rep2.passed);
    assert!(rep2.process_churn);
    assert!(rep2.reaped_child_cpu_percent.unwrap() > 1.2);
}

#[test]
fn explicit_snapshot_error_acceptance_enforces_reason_and_release_rules() {
    let mut missing_reason = SnapshotErrorAcceptance::default();
    missing_reason.accepted_kinds.insert(SnapshotErrorKind::AccessDenied);
    assert!(missing_reason.validate().is_err());

    let mut valid_accept = SnapshotErrorAcceptance::default();
    valid_accept.accepted_kinds.insert(SnapshotErrorKind::AccessDenied);
    valid_accept.reason = Some("elevated optional broker inspected unelevated".to_owned());
    assert!(valid_accept.validate().is_ok());

    let broker_err = SnapshotError {
        kind: SnapshotErrorKind::AccessDenied,
        pid: Some(7),
        process_name: Some("mpt-broker.exe".to_owned()),
        message: "access denied".to_owned(),
        os_code: Some(5),
    };
    let core_err = SnapshotError {
        kind: SnapshotErrorKind::AccessDenied,
        pid: Some(1),
        process_name: Some("mpt-core.exe".to_owned()),
        message: "access denied".to_owned(),
        os_code: Some(5),
    };
    let reuse_err = SnapshotError {
        kind: SnapshotErrorKind::PidReused,
        pid: Some(7),
        process_name: Some("mpt-broker.exe".to_owned()),
        message: "pid reused".to_owned(),
        os_code: None,
    };
    assert!(valid_accept.accepts(&broker_err, true));
    assert!(!valid_accept.accepts(&core_err, true), "core binary cannot be waived in release mode");
    assert!(!valid_accept.accepts(&reuse_err, true), "pid_reused is never waivable in release mode");

    let snap = make_snapshot(
        0.0,
        Platform::Windows,
        EvidenceSource::LiveOs,
        vec![make_process(1, 0, "mpt-core.exe", r"C:\mpt\mpt-core.exe", Some(40 * MIB), Some(45 * MIB), Some(0.0), Some(0.0), Some(1))],
        vec![broker_err],
    );
    let rejected = evaluate_snapshot(&snap, &snap, &SnapshotErrorAcceptance::default());
    assert!(!rejected.passed);
    let accepted = evaluate_snapshot(&snap, &snap, &valid_accept);
    assert!(accepted.passed);
    assert_eq!(accepted.accepted_errors.len(), 1);
}

#[test]
fn ab_compare_detects_improvement_regression_and_mismatches() {
    let mk = |priv_mib: u64, cpu: f64, scenario: &str, platform: &str| {
        JsonObj::new()
            .insert("platform", JsonValue::String(platform.to_owned()))
            .insert("architecture", JsonValue::String("x86_64".to_owned()))
            .insert("scenario", JsonValue::String(scenario.to_owned()))
            .insert("qualifies_for_release", JsonValue::Bool(true))
            .insert("desktop_private_commit_bytes", JsonValue::from_u64(priv_mib * MIB))
            .insert("desktop_resident_bytes", JsonValue::from_u64((priv_mib + 10) * MIB))
            .insert("total_cpu_percent", JsonValue::from_f64(cpu))
            .insert(
                "buckets",
                JsonObj::new()
                    .insert(
                        "shell",
                        JsonObj::new()
                            .insert("private_commit_bytes", JsonValue::from_u64(40 * MIB))
                            .insert("resident_bytes", JsonValue::from_u64(48 * MIB))
                            .insert("total_cpu_percent", JsonValue::from_f64(0.05))
                            .build(),
                    )
                    .build(),
            )
            .insert("processes", JsonValue::Array(vec![]))
            .build()
    };

    let base = mk(120, 0.5, "idle-baseline", "windows");
    let better = mk(100, 0.3, "idle-baseline", "windows");
    let worse = mk(125, 0.5, "idle-baseline", "windows");
    let wrong_os = mk(100, 0.3, "idle-baseline", "macos");

    let ok = compare_reports(&base, &better, &ComparePolicy::default()).expect("compare");
    assert!(ok.passed);
    assert!(ok.to_markdown().contains("PASS"));

    let bad = compare_reports(&base, &worse, &ComparePolicy::default()).expect("compare");
    assert!(!bad.passed);
    assert!(bad.regressions.iter().any(|r| r.contains("+5.00 MiB")));

    assert!(compare_reports(&base, &wrong_os, &ComparePolicy::default()).is_err());
}

fn write_executable_fixture(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent");
    }
    fs::write(path, bytes).expect("write fixture binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).expect("stat fixture").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod fixture");
    }
}

fn write_plist_fixture(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create plist parent");
    }
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n{body}</dict>\n</plist>\n"
    );
    fs::write(path, xml).expect("write plist fixture");
}

fn outer_macos_plist(version: &str, min_os: &str, lsui: bool, include_scheme: bool) -> String {
    let url_block = if include_scheme {
        "  <key>CFBundleURLTypes</key>\n\
           <array><dict>\n\
             <key>CFBundleURLName</key><string>com.mypowertools.activation</string>\n\
             <key>CFBundleURLSchemes</key><array><string>mypowertools</string></array>\n\
           </dict></array>\n"
    } else {
        ""
    };
    format!(
        "  <key>CFBundleIdentifier</key><string>com.mypowertools.desktop</string>\n\
           <key>CFBundleExecutable</key><string>MyPowerTools</string>\n\
           <key>CFBundleShortVersionString</key><string>{version}</string>\n\
           <key>CFBundleVersion</key><string>{version}</string>\n\
           <key>LSMinimumSystemVersion</key><string>{min_os}</string>\n\
           <key>LSUIElement</key><{lsui}/>\n\
           {url_block}"
    )
}

fn helper_macos_plist(
    bundle_id: &str,
    exe: &str,
    version: &str,
    min_os: &str,
    flag_key: &str,
    include_url_types: bool,
) -> String {
    let url_block = if include_url_types {
        "  <key>CFBundleURLTypes</key><array/>\n"
    } else {
        ""
    };
    format!(
        "  <key>CFBundleIdentifier</key><string>{bundle_id}</string>\n\
           <key>CFBundleExecutable</key><string>{exe}</string>\n\
           <key>CFBundleShortVersionString</key><string>{version}</string>\n\
           <key>CFBundleVersion</key><string>{version}</string>\n\
           <key>LSMinimumSystemVersion</key><string>{min_os}</string>\n\
           <key>{flag_key}</key><true/>\n\
           {url_block}"
    )
}

fn build_clean_macos_app(root: &Path, version: &str) {
    let macho = build_macho64_arm64();
    write_plist_fixture(
        &root.join("Contents/Info.plist"),
        &outer_macos_plist(version, "13.0", true, true),
    );
    write_executable_fixture(&root.join("Contents/MacOS/MyPowerTools"), &macho);
    for cli in ["mpt", "mpt-updater", "mpt-transfer-mcp"] {
        write_executable_fixture(&root.join(format!("Contents/MacOS/Cli/{cli}")), &macho);
    }
    let runner_dir = root.join("Contents/MacOS/Helpers/MyPowerTools Runner.app");
    write_plist_fixture(
        &runner_dir.join("Contents/Info.plist"),
        &helper_macos_plist("com.mypowertools.runner", "mpt-core", version, "13.0", "LSUIElement", false),
    );
    write_executable_fixture(&runner_dir.join("Contents/MacOS/mpt-core"), &macho);

    let web_dir = root.join("Contents/MacOS/Helpers/MyPowerTools Web.app");
    write_plist_fixture(
        &web_dir.join("Contents/Info.plist"),
        &helper_macos_plist("com.mypowertools.web", "mpt-web", version, "13.0", "LSUIElement", false),
    );
    write_executable_fixture(&web_dir.join("Contents/MacOS/mpt-web"), &macho);

    fs::create_dir_all(root.join("Contents/MacOS/modules")).expect("create modules");
    fs::create_dir_all(root.join("Contents/MacOS/ServiceUnits")).expect("create ServiceUnits");
    fs::write(root.join("Contents/MacOS/ServiceUnits/runner-hosted"), "1\n")
        .expect("write runner-hosted");
}

#[test]
fn audit_release_accepts_clean_8_binaries_and_rejects_dotnet_and_tampering() {
    let dir = TempDir::new("audit-clean");
    let mut files_json = Vec::new();
    for &name in WINDOWS_REQUIRED_BINARIES {
        let filename = format!("{name}.exe");
        let subsystem = if name == "MyPowerTools" { 2 } else { 3 };
        let bytes = build_pe64(subsystem, 0, 0, b"clean native rust binary");
        let full = dir.path().join(&filename);
        fs::write(&full, &bytes).expect("write binary");
        files_json.push(
            JsonObj::new()
                .insert("path", JsonValue::String(filename))
                .insert("sha256", JsonValue::String(sha256_hex(&bytes)))
                .build(),
        );
    }
    let manifest_path = dir.path().join("manifest.json");
    let manifest = JsonObj::new()
        .insert("algorithm", JsonValue::String("sha256".to_owned()))
        .insert("files", JsonValue::Array(files_json))
        .build();
    fs::write(&manifest_path, manifest.to_json_pretty()).expect("write manifest");

    let opts = AuditOptions {
        platform: Platform::Windows,
        manifest_path: Some(manifest_path.clone()),
        strict: true,
        ..AuditOptions::default()
    };
    let clean = audit_release(dir.path(), &opts).expect("audit");
    assert!(clean.passed, "findings={:?}", clean.findings);
    assert_eq!(clean.layout, ReleaseLayout::WindowsFlat);
    assert!(clean.dotnet_clean);
    assert_eq!(clean.binaries.len(), WINDOWS_REQUIRED_BINARIES.len());
    assert!(clean.allowlisted_sidecars.is_empty());

    // Verify PE, Mach-O, and ELF header parsers directly.
    let macho_path = dir.path().join("sample-macho");
    fs::write(&macho_path, build_macho64_arm64()).expect("write macho");
    let mh = inspect_binary_header(&macho_path).expect("inspect").expect("header");
    assert_eq!(mh.format, "macho_64");
    assert_eq!(mh.arch, "aarch64");
    fs::remove_file(&macho_path).ok();

    let elf_path = dir.path().join("sample-elf");
    fs::write(&elf_path, build_elf64_x86_64()).expect("write elf");
    let eh = inspect_binary_header(&elf_path).expect("inspect").expect("header");
    assert_eq!(eh.format, "elf");
    assert_eq!(eh.arch, "x86_64");
    fs::remove_file(&elf_path).ok();

    // Inject renamed managed PE (CLR header) + UTF-16LE hostfxr marker + tampered binary + console GUI shell.
    let managed_bytes = build_pe64(3, 0x2000, 72, b"");
    fs::write(dir.path().join("sneaky.dll"), managed_bytes).expect("write managed");
    let utf16_marker: Vec<u8> = "Microsoft.NETCore.App"
        .bytes()
        .flat_map(|b| [b, 0u8])
        .collect();
    fs::write(dir.path().join("mpt-core.exe"), build_pe64(3, 0, 0, &utf16_marker)).expect("tamper");
    fs::write(dir.path().join("MyPowerTools.exe"), build_pe64(3, 0, 0, b"wrong subsystem")).expect("cui gui");

    let dirty = audit_release(dir.path(), &opts).expect("audit dirty");
    assert!(!dirty.passed);
    assert!(!dirty.dotnet_clean);
    assert!(dirty.findings.iter().any(|f| f.code == "dotnet_clr_header"));
    assert!(dirty.findings.iter().any(|f| f.code == "dotnet_runtime_marker"));
    assert!(dirty.findings.iter().any(|f| f.code == "manifest_hash_mismatch"));
    assert!(dirty.findings.iter().any(|f| f.code == "shell_console_subsystem"));
}

#[test]
fn audit_windows_flat_supports_mpt_capture_sidecars_and_rejects_bad_layout_and_dotnet() {
    let dir = TempDir::new("audit-win-capture");
    for &name in WINDOWS_REQUIRED_BINARIES {
        let subsystem = if name == "MyPowerTools" { 2 } else { 3 };
        let bytes = build_pe64(subsystem, 0, 0, b"clean native rust");
        fs::write(dir.path().join(format!("{name}.exe")), bytes).expect("write exe");
    }
    fs::create_dir_all(dir.path().join("assets")).expect("create assets");
    fs::write(dir.path().join("assets/icon.svg"), "<svg/>").expect("write asset");
    fs::write(dir.path().join("build-provenance.json"), "{}").expect("write prov");

    let mut opts = AuditOptions {
        platform: Platform::Windows,
        strict: true,
        ..AuditOptions::default()
    };

    // Built-in mpt-capture is a required primary Windows binary (not an optional sidecar).
    fs::write(
        dir.path().join("mpt-capture.exe"),
        build_pe64(3, 0, 0, b"native capture"),
    )
    .expect("write capture");
    let with_capture = audit_release(dir.path(), &opts).expect("audit with capture");
    assert!(with_capture.passed, "findings={:?}", with_capture.findings);
    assert_eq!(with_capture.binaries.len(), 10);
    assert!(with_capture.allowlisted_sidecars.is_empty());

    // Caller-allowlisted Rust sidecar passes when listed, fails when unlisted.
    fs::write(
        dir.path().join("custom-sidecar.exe"),
        build_pe64(3, 0, 0, b"clean sidecar"),
    )
    .expect("write sidecar");
    let unlisted = audit_release(dir.path(), &opts).expect("audit unlisted");
    assert!(!unlisted.passed);
    assert!(unlisted.findings.iter().any(|f| f.code == "unexpected_binary"));

    opts.allowed_rust_sidecars.insert("custom-sidecar".to_owned());
    let listed = audit_release(dir.path(), &opts).expect("audit listed");
    assert!(listed.passed, "findings={:?}", listed.findings);

    // Allowlisted Rust sidecar MUST still fail on CLR header or .NET markers.
    fs::write(
        dir.path().join("mpt-capture.exe"),
        build_pe64(3, 0x2000, 72, b""),
    )
    .expect("write managed capture");
    let managed_capture = audit_release(dir.path(), &opts).expect("audit managed capture");
    assert!(!managed_capture.passed);
    assert!(!managed_capture.dotnet_clean);
    assert!(
        managed_capture
            .findings
            .iter()
            .any(|f| f.code == "dotnet_clr_header" && f.path == "mpt-capture.exe")
    );

    let utf16_hostfxr: Vec<u8> = "hostfxr_initialize_for_runtime_config"
        .bytes()
        .flat_map(|b| [b, 0u8])
        .collect();
    fs::write(
        dir.path().join("custom-sidecar.exe"),
        build_pe64(3, 0, 0, &utf16_hostfxr),
    )
    .expect("write hostfxr sidecar");
    let marker_sidecar = audit_release(dir.path(), &opts).expect("audit marker sidecar");
    assert!(!marker_sidecar.passed);
    assert!(!marker_sidecar.dotnet_clean);
    assert!(
        marker_sidecar
            .findings
            .iter()
            .any(|f| f.code == "dotnet_runtime_marker" && f.path == "custom-sidecar.exe")
    );

    // Restore clean sidecar, then verify wrong-format & misplaced binaries & explicit required mpt-capture.
    fs::write(
        dir.path().join("custom-sidecar.exe"),
        build_pe64(3, 0, 0, b"clean sidecar"),
    )
    .expect("restore sidecar");
    fs::write(dir.path().join("mpt-capture.exe"), build_macho64_arm64())
        .expect("write macho as exe");
    let wrong_fmt = audit_release(dir.path(), &opts).expect("audit wrong fmt");
    assert!(!wrong_fmt.passed);
    assert!(
        wrong_fmt
            .findings
            .iter()
            .any(|f| f.code == "invalid_binary_format" && f.path == "mpt-capture.exe")
    );

    fs::remove_file(dir.path().join("mpt-capture.exe")).unwrap();
    let mut require_capture = opts.clone();
    require_capture.expected_binaries = OFFICIAL_BINARIES
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let missing_capture = audit_release(dir.path(), &require_capture).expect("audit missing cap");
    assert!(!missing_capture.passed);
    assert!(missing_capture.missing_binaries.iter().any(|b| b == "mpt-capture"));

    // Move mpt-core.exe into Runner/ subdir and remove mpt-broker.exe; add forbidden layout-spec dirs/files.
    fs::create_dir_all(dir.path().join("Runner")).unwrap();
    fs::rename(
        dir.path().join("mpt-core.exe"),
        dir.path().join("Runner/mpt-core.exe"),
    )
    .unwrap();
    fs::remove_file(dir.path().join("mpt-broker.exe")).unwrap();
    fs::create_dir_all(dir.path().join("Runtime/dotnet")).unwrap();
    fs::create_dir_all(dir.path().join("shared/Microsoft.WindowsDesktop.App")).unwrap();
    fs::create_dir_all(dir.path().join("host/fxr")).unwrap();
    fs::write(
        dir.path().join("RemoteNotifications.Service.exe"),
        build_pe64(3, 0, 0, b"legacy"),
    )
    .unwrap();
    let bad_layout = audit_release(dir.path(), &opts).expect("audit bad layout");
    assert!(!bad_layout.passed);
    assert!(!bad_layout.dotnet_clean);
    assert!(
        bad_layout
            .findings
            .iter()
            .any(|f| f.code == "wrong_binary_layout" && f.path == "Runner/mpt-core.exe")
    );
    assert!(bad_layout.missing_binaries.iter().any(|b| b == "mpt-core"));
    assert!(bad_layout.missing_binaries.iter().any(|b| b == "mpt-broker"));
    assert!(bad_layout.findings.iter().any(|f| f.code == "dotnet_runtime_dir"));
    assert!(bad_layout.findings.iter().any(|f| f.code == "legacy_dotnet_host"));
}

#[test]
fn audit_requires_maintenance_and_builtin_capture() {
    let dir = TempDir::new("audit-win-required-ten");
    for &name in WINDOWS_REQUIRED_BINARIES {
        let subsystem = if name == "MyPowerTools" { 2 } else { 3 };
        let bytes = build_pe64(subsystem, 0, 0, b"clean native rust");
        fs::write(dir.path().join(format!("{name}.exe")), bytes).expect("write exe");
    }

    let opts = AuditOptions {
        platform: Platform::Windows,
        strict: true,
        ..AuditOptions::default()
    };
    let clean = audit_release(dir.path(), &opts).expect("audit clean ten");
    assert!(clean.passed, "findings={:?}", clean.findings);
    assert_eq!(clean.layout, ReleaseLayout::WindowsFlat);
    assert!(clean.dotnet_clean);
    assert_eq!(WINDOWS_REQUIRED_BINARIES.len(), 10);
    assert_eq!(OFFICIAL_BINARIES.len(), 10);
    assert_eq!(clean.binaries.len(), 10);
    assert!(clean.allowlisted_sidecars.is_empty());
    assert!(clean.missing_binaries.is_empty());
    assert!(clean.binaries.iter().any(|b| b.name == "mpt-capture"));
    assert!(clean.binaries.iter().any(|b| b.name == "mpt-maintenance"));

    // Missing mpt-maintenance.exe must fail.
    let maint_bytes = fs::read(dir.path().join("mpt-maintenance.exe")).expect("read maintenance");
    fs::remove_file(dir.path().join("mpt-maintenance.exe")).expect("remove maintenance");
    let missing_maint = audit_release(dir.path(), &opts).expect("audit missing maintenance");
    assert!(!missing_maint.passed);
    assert_eq!(missing_maint.missing_binaries, vec!["mpt-maintenance"]);
    assert!(missing_maint.findings.iter().any(|f| {
        f.code == "missing_official_binary" && f.path == "mpt-maintenance.exe"
    }));
    fs::write(dir.path().join("mpt-maintenance.exe"), &maint_bytes).expect("restore maintenance");

    // Missing mpt-capture.exe must fail even though it was previously optional.
    let capture_bytes = fs::read(dir.path().join("mpt-capture.exe")).expect("read capture");
    fs::remove_file(dir.path().join("mpt-capture.exe")).expect("remove capture");
    let missing_capture = audit_release(dir.path(), &opts).expect("audit missing capture");
    assert!(!missing_capture.passed);
    assert_eq!(missing_capture.missing_binaries, vec!["mpt-capture"]);
    assert!(missing_capture.findings.iter().any(|f| {
        f.code == "missing_official_binary" && f.path == "mpt-capture.exe"
    }));

    // Misplaced copies under a subdirectory fail layout checks and stay missing at root.
    fs::create_dir_all(dir.path().join("tools")).expect("create tools dir");
    fs::rename(
        dir.path().join("mpt-maintenance.exe"),
        dir.path().join("tools/mpt-maintenance.exe"),
    )
    .expect("move maintenance");
    fs::write(dir.path().join("tools/mpt-capture.exe"), &capture_bytes)
        .expect("write misplaced capture");
    let misplaced = audit_release(dir.path(), &opts).expect("audit misplaced");
    assert!(!misplaced.passed);
    assert!(
        misplaced
            .missing_binaries
            .iter()
            .any(|b| b == "mpt-maintenance")
    );
    assert!(
        misplaced
            .missing_binaries
            .iter()
            .any(|b| b == "mpt-capture")
    );
    assert!(misplaced.findings.iter().any(|f| {
        f.code == "wrong_binary_layout" && f.path == "tools/mpt-maintenance.exe"
    }));
    assert!(misplaced.findings.iter().any(|f| {
        f.code == "wrong_binary_layout" && f.path == "tools/mpt-capture.exe"
    }));
    fs::remove_dir_all(dir.path().join("tools")).expect("remove tools dir");

    // Managed CLR header on mpt-maintenance.exe and UTF-16LE .NET marker on mpt-capture.exe fail.
    fs::write(
        dir.path().join("mpt-maintenance.exe"),
        build_pe64(3, 0x2000, 72, b""),
    )
    .expect("write managed maintenance");
    let utf16_marker: Vec<u8> = "Microsoft.NETCore.App"
        .bytes()
        .flat_map(|b| [b, 0u8])
        .collect();
    fs::write(
        dir.path().join("mpt-capture.exe"),
        build_pe64(3, 0, 0, &utf16_marker),
    )
    .expect("write marked capture");
    let dirty = audit_release(dir.path(), &opts).expect("audit managed maintenance and capture");
    assert!(!dirty.passed);
    assert!(!dirty.dotnet_clean);
    assert!(dirty.findings.iter().any(|f| {
        f.code == "dotnet_clr_header" && f.path == "mpt-maintenance.exe"
    }));
    assert!(dirty.findings.iter().any(|f| {
        f.code == "dotnet_runtime_marker" && f.path == "mpt-capture.exe"
    }));

    // On WindowsFlat, mpt-capture.exe is no longer implicitly allowlisted when omitted from expected_binaries.
    fs::write(dir.path().join("mpt-maintenance.exe"), &maint_bytes).expect("restore maintenance");
    fs::write(dir.path().join("mpt-capture.exe"), &capture_bytes).expect("restore capture");
    let mut nine_only = opts.clone();
    nine_only.expected_binaries = WINDOWS_REQUIRED_BINARIES
        .iter()
        .filter(|name| **name != "mpt-capture")
        .map(|name| (*name).to_owned())
        .collect();
    let unexpected_capture =
        audit_release(dir.path(), &nine_only).expect("audit unexpected capture");
    assert!(!unexpected_capture.passed);
    assert!(unexpected_capture.findings.iter().any(|f| {
        f.code == "unexpected_binary" && f.path == "mpt-capture.exe"
    }));

    // macOS app bundle rejects unallowlisted Windows-only mpt-maintenance with unexpected_binary.
    let mac_dir = TempDir::new("audit-macos-rejects-maintenance");
    let app = mac_dir.path().join("MyPowerTools.app");
    build_clean_macos_app(&app, "0.3.27");
    write_executable_fixture(
        &app.join("Contents/MacOS/Cli/mpt-maintenance"),
        &build_macho64_arm64(),
    );
    let mac_opts = AuditOptions {
        platform: Platform::MacOs,
        expected_version: Some("0.3.27".to_owned()),
        strict: true,
        ..AuditOptions::default()
    };
    let mac_rep = audit_release(&app, &mac_opts).expect("audit macos with maintenance");
    assert!(!mac_rep.passed);
    assert!(mac_rep.findings.iter().any(|f| {
        f.code == "unexpected_binary" && f.path == "Contents/MacOS/Cli/mpt-maintenance"
    }));
}

#[test]
fn audit_macos_app_layout_accepts_bundle_and_helpers_and_rejects_violations() {
    let dir = TempDir::new("audit-macos-app");
    let app = dir.path().join("MyPowerTools.app");
    build_clean_macos_app(&app, "0.3.27");

    let opts = AuditOptions {
        platform: Platform::MacOs,
        expected_version: Some("0.3.27".to_owned()),
        strict: true,
        ..AuditOptions::default()
    };
    let clean = audit_release(&app, &opts).expect("audit macos clean");
    assert!(clean.passed, "findings={:?}", clean.findings);
    assert_eq!(clean.layout, ReleaseLayout::MacOsApp);
    assert!(clean.dotnet_clean);
    assert_eq!(clean.binaries.len(), MACOS_REQUIRED_BINARIES.len());
    assert!(clean.allowlisted_sidecars.is_empty());
    assert!(clean.findings.is_empty(), "expected zero warnings, got {:?}", clean.findings);

    // Add allowlisted mpt-capture + all 3 optional preserved helper bundles (no duplicate warnings).
    let macho = build_macho64_arm64();
    write_executable_fixture(&app.join("Contents/MacOS/Cli/mpt-capture"), &macho);
    let optional = [
        ("MyPowerTools Shell.app", "com.mypowertools.shell", "MyPowerTools", "LSUIElement"),
        (
            "MyPowerTools ServiceManager.app",
            "com.mypowertools.servicemanager",
            "mpt-core",
            "LSBackgroundOnly",
        ),
        (
            "MyPowerTools Remote Notifications.app",
            "com.mypowertools.remote-notifications",
            "mpt-core",
            "LSUIElement",
        ),
    ];
    for (bundle, id, exe, flag) in optional {
        let hdir = app.join("Contents/MacOS/Helpers").join(bundle);
        write_plist_fixture(
            &hdir.join("Contents/Info.plist"),
            &helper_macos_plist(id, exe, "0.3.27", "13.0", flag, false),
        );
        write_executable_fixture(&hdir.join("Contents/MacOS").join(exe), &macho);
    }
    let with_helpers = audit_release(&app, &opts).expect("audit macos helpers");
    assert!(with_helpers.passed, "findings={:?}", with_helpers.findings);
    assert_eq!(with_helpers.binaries.len(), 7);
    assert_eq!(with_helpers.allowlisted_sidecars.len(), 1);
    assert_eq!(with_helpers.allowlisted_sidecars[0].name, "mpt-capture");
    assert!(
        !with_helpers
            .findings
            .iter()
            .any(|f| f.code == "duplicate_official_binary")
    );

    // Inject Windows-only binary, misplaced binary, .dll, .pdb, legacy host, empty dotnet-runtime dir, bad plist.
    write_executable_fixture(&app.join("Contents/MacOS/Cli/mpt-broker"), &macho);
    write_executable_fixture(&app.join("Contents/MacOS/mpt-core"), &macho);
    fs::write(app.join("Contents/MacOS/extra.dll"), b"not native").unwrap();
    fs::write(app.join("Contents/MacOS/symbols.pdb"), b"pdb").unwrap();
    write_executable_fixture(&app.join("Contents/MacOS/MyPowerTools.Shell.Avalonia"), &macho);
    fs::create_dir_all(app.join("Contents/MacOS/dotnet-runtime")).unwrap();
    write_plist_fixture(
        &app.join("Contents/Info.plist"),
        &outer_macos_plist("0.3.26", "12.0", false, false),
    );
    write_plist_fixture(
        &app.join("Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/Info.plist"),
        &helper_macos_plist("com.mypowertools.web", "mpt-web", "0.3.27", "13.0", "LSUIElement", true),
    );
    fs::remove_file(app.join("Contents/MacOS/ServiceUnits/runner-hosted")).unwrap();

    let bad = audit_release(&app, &opts).expect("audit macos dirty");
    assert!(!bad.passed);
    assert!(!bad.dotnet_clean);
    for code in [
        "unexpected_binary",
        "wrong_binary_layout",
        "dotnet_assembly",
        "debug_pdb",
        "legacy_dotnet_host",
        "dotnet_runtime_dir",
        "plist_min_os_too_low",
        "plist_version_mismatch",
        "plist_lsui_element_required",
        "plist_url_scheme_missing",
        "plist_forbidden_url_types",
        "runner_hosted_marker_missing",
    ] {
        assert!(
            bad.findings.iter().any(|f| f.code == code),
            "expected finding '{code}', got {:?}",
            bad.findings
        );
    }
}

#[test]
fn audit_macos_installer_layout_accepts_valid_and_rejects_missing_or_dotnet() {
    let dir = TempDir::new("audit-macos-installer");
    let app = dir.path().join("MyPowerTools Installer.app");
    let macho = build_macho64_arm64();
    write_plist_fixture(
        &app.join("Contents/Info.plist"),
        "  <key>CFBundleIdentifier</key><string>com.mypowertools.installer</string>\n\
           <key>CFBundleExecutable</key><string>mpt-installer-mac</string>\n\
           <key>CFBundleShortVersionString</key><string>0.3.27</string>\n\
           <key>CFBundleVersion</key><string>0.3.27</string>\n\
           <key>LSMinimumSystemVersion</key><string>13.0</string>\n",
    );
    write_executable_fixture(&app.join("Contents/MacOS/mpt-installer-mac"), &macho);
    write_executable_fixture(&app.join("Contents/MacOS/mpt-updater"), &macho);

    let opts = AuditOptions {
        platform: Platform::MacOs,
        expected_version: Some("0.3.27".to_owned()),
        strict: true,
        ..AuditOptions::default()
    };
    let clean = audit_release(&app, &opts).expect("audit installer");
    assert!(clean.passed, "findings={:?}", clean.findings);
    assert_eq!(clean.layout, ReleaseLayout::MacOsInstaller);
    assert_eq!(clean.binaries.len(), 2);

    // Extra mpt-capture + .dll + missing mpt-updater must fail.
    write_executable_fixture(&app.join("Contents/MacOS/mpt-capture"), &macho);
    fs::write(app.join("Contents/MacOS/legacy.dll"), b"bad").unwrap();
    fs::remove_file(app.join("Contents/MacOS/mpt-updater")).unwrap();
    let bad = audit_release(&app, &opts).expect("audit bad installer");
    assert!(!bad.passed);
    assert!(!bad.dotnet_clean);
    assert!(bad.missing_binaries.iter().any(|b| b == "mpt-updater"));
    assert!(bad.findings.iter().any(|f| f.code == "unexpected_binary"));
    assert!(bad.findings.iter().any(|f| f.code == "dotnet_assembly"));
}

#[test]
fn nav_100_and_soak_24h_hooks_validate_stability_and_detect_leaks() {
    let stable: Vec<NavSample> = (0..105)
        .map(|i| NavSample {
            index: i,
            route: "home".to_owned(),
            private_commit_bytes: 40 * MIB + ((i % 3) as u64) * 64 * 1024,
            resident_bytes: 55 * MIB,
            handle_count: Some(150),
            pids: vec![1, 2],
        })
        .collect();
    let ok = analyze_nav_samples(&stable, EvidenceSource::LiveOs, &NavHookPolicy::default(), true);
    assert!(ok.passed);
    assert!(ok.qualifies_for_release);

    let leaking: Vec<NavSample> = (0..105)
        .map(|i| NavSample {
            index: i,
            route: "settings".to_owned(),
            private_commit_bytes: 40 * MIB + (i as u64) * 256 * 1024, // 256 KiB/nav > 128 limit
            resident_bytes: 55 * MIB,
            handle_count: Some(150),
            pids: vec![1, 2],
        })
        .collect();
    let bad = analyze_nav_samples(&leaking, EvidenceSource::LiveOs, &NavHookPolicy::default(), true);
    assert!(!bad.passed);
    assert!(!bad.qualifies_for_release);

    // 24h soak init, checkpoint append, analyze pass + leak failure.
    let dir = TempDir::new("soak");
    let plan = dir.path().join("plan.json");
    let cp_path = dir.path().join("soak.jsonl");
    write_soak_plan(&plan, &cp_path, &SoakPolicy::default(), "idle-baseline").expect("plan");
    assert!(plan.is_file());
    for hour in 0..=24 {
        let cp = JsonObj::new()
            .insert("timestamp_secs", JsonValue::from_f64((hour * 3600) as f64))
            .insert("evidence_source", JsonValue::String("live_os".to_owned()))
            .insert("desktop_private_commit_bytes", JsonValue::from_u64(80 * MIB))
            .insert("desktop_resident_bytes", JsonValue::from_u64(100 * MIB))
            .insert("total_cpu_percent", JsonValue::from_f64(0.25))
            .insert("shell_cpu_percent", JsonValue::from_f64(0.02))
            .insert("handle_count", JsonValue::from_u64(200))
            .insert("error_count", JsonValue::from_u64(0))
            .insert("pids", JsonValue::Array(vec![JsonValue::from_u64(1), JsonValue::from_u64(2)]))
            .build();
        append_soak_checkpoint(&cp_path, &cp).expect("append");
    }
    let soak_ok = analyze_soak_file(
        &cp_path,
        &SoakPolicy {
            max_gap_secs: 3600.0,
            ..SoakPolicy::default()
        },
        true,
    )
    .expect("analyze");
    assert!(soak_ok.passed, "issues={:?}", soak_ok.issues);
    assert!(soak_ok.qualifies_for_release);

    let soak_gap_fail = analyze_soak_file(&cp_path, &SoakPolicy::default(), true).expect("analyze gap");
    assert!(!soak_gap_fail.passed);
}

#[test]
fn gate_rejects_fixture_evidence_in_release_profile_and_checks_workspace_hygiene() {
    let dir = TempDir::new("gate");
    let ws_ok = dir.path().join("ws.json");
    let fake_idle = dir.path().join("idle.json");
    fs::write(&ws_ok, r#"{"passed":true}"#).expect("write ws");
    fs::write(
        &fake_idle,
        r#"{"passed":true,"evidence_source":"fixture","qualifies_for_release":false,"elapsed_secs":120}"#,
    )
    .expect("write idle");

    let ci = evaluate_gate(&GateInputs {
        profile: Some(GateProfile::CiOffline),
        workspace_report: Some(ws_ok.clone()),
        ..GateInputs::default()
    });
    assert!(ci.passed);

    let rel = evaluate_gate(&GateInputs {
        profile: Some(GateProfile::MacOsRelease),
        workspace_report: Some(ws_ok),
        idle_baseline: Some(fake_idle),
        allow_diagnostic: false,
        ..GateInputs::default()
    });
    assert!(!rel.passed);
    assert_eq!(
        rel.checks.iter().find(|c| c.id == "G3-idle-baseline").unwrap().status,
        CheckStatus::Fail
    );

    // Build a minimal repo fixture for check_workspace.
    let repo = TempDir::new("repo-check");
    fs::create_dir_all(repo.path().join(".github/workflows")).unwrap();
    fs::create_dir_all(repo.path().join("desktop/quality/scripts")).unwrap();
    fs::write(
        repo.path().join(".github/workflows/rust-desktop.yml"),
        "on:\n  pull_request:\n  workflow_dispatch:\npermissions:\n  contents: read\njobs: {}\n",
    )
    .unwrap();
    fs::write(
        repo.path().join("desktop/quality/Cargo.toml"),
        "[package]\nname = \"mpt-quality\"\nedition = \"2024\"\n[dependencies]\n",
    )
    .unwrap();
    assert!(check_workspace(repo.path()).passed);

    // Injecting secrets + push trigger must fail W1.
    fs::write(
        repo.path().join(".github/workflows/rust-desktop.yml"),
        "on:\n  push:\n  pull_request:\n  workflow_dispatch:\npermissions:\n  contents: read\nenv:\n  T: ${{ secrets.FOO }}\n",
    )
    .unwrap();
    assert!(!check_workspace(repo.path()).passed);
}

#[test]
fn typed_cli_rejects_unknown_flags_and_runs_offline_fixture_measurement() {
    assert!(parse_args(&["snapshot".to_owned(), "--allow-elevate".to_owned()]).is_err());
    assert!(parse_args(&["measure".to_owned(), "--duration-secs".to_owned(), "nan".to_owned(), "--output".to_owned(), "x".to_owned()]).is_err());
    assert!(parse_args(&["snapshot".to_owned(), "--accept-snapshot-error".to_owned(), "made_up".to_owned()]).is_err());
    assert!(parse_args(&["audit-release".to_owned(), "--release-dir".to_owned(), "x".to_owned(), "--layout".to_owned(), "bogus".to_owned()]).is_err());
    assert!(parse_args(&["audit-release".to_owned(), "--release-dir".to_owned(), "x".to_owned(), "--expected-version".to_owned(), "1.2".to_owned()]).is_err());
    assert!(
        parse_args(&[
            "audit-release".to_owned(),
            "--release-dir".to_owned(),
            "x".to_owned(),
            "--platform".to_owned(),
            "macos".to_owned(),
            "--layout".to_owned(),
            "macos-app".to_owned(),
            "--allow-rust-sidecar".to_owned(),
            "mpt-extra".to_owned(),
            "--expected-version".to_owned(),
            "0.3.27".to_owned(),
        ])
        .is_ok()
    );

    let dir = TempDir::new("cli");
    let fixture_path = dir.path().join("fixture.json");
    let out_path = dir.path().join("report.json");
    let fixture = JsonObj::new()
        .insert(
            "snapshots",
            JsonValue::Array(vec![
                JsonObj::new()
                    .insert("timestamp_secs", JsonValue::from_f64(0.0))
                    .insert("platform", JsonValue::String("windows".to_owned()))
                    .insert(
                        "processes",
                        JsonValue::Array(vec![make_process(1, 0, "mpt-core.exe", r"C:\mpt\mpt-core.exe", Some(40 * MIB), Some(50 * MIB), Some(0.0), Some(0.0), Some(10)).to_json()]),
                    )
                    .build(),
                JsonObj::new()
                    .insert("timestamp_secs", JsonValue::from_f64(120.0))
                    .insert("platform", JsonValue::String("windows".to_owned()))
                    .insert(
                        "processes",
                        JsonValue::Array(vec![make_process(1, 0, "mpt-core.exe", r"C:\mpt\mpt-core.exe", Some(40 * MIB), Some(50 * MIB), Some(0.1), Some(0.1), Some(10)).to_json()]),
                    )
                    .build(),
            ]),
        )
        .build();
    fs::write(&fixture_path, fixture.to_json_pretty()).unwrap();

    let bad = run_cli_bin(&["snapshot", "--bogus-flag"]);
    assert_eq!(bad.status.code(), Some(ExitCode::Usage.as_i32()));

    let ok = run_cli_bin(&[
        "measure",
        "--scenario",
        "shell-closed",
        "--from-fixture",
        fixture_path.to_str().unwrap(),
        "--warmup-secs",
        "60",
        "--allow-diagnostic",
        "--output",
        out_path.to_str().unwrap(),
    ]);
    assert_eq!(ok.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&ok.stderr));
    let parsed = JsonValue::parse(&fs::read_to_string(&out_path).unwrap()).unwrap();
    assert_eq!(parsed.get("evidence_source").and_then(JsonValue::as_str), Some("fixture"));
    assert_eq!(parsed.get("qualifies_for_release").and_then(JsonValue::as_bool), Some(false));
    assert_eq!(parsed.get("passed").and_then(JsonValue::as_bool), Some(true));

    // Also verify default budget policy output stays intact.
    assert!(BudgetPolicy::default().meets_release_limits());
}
