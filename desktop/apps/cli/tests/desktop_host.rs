//! End-to-end read-only integration test pairing the Rust CLI with an in-process `mpt-core`
//! host over private temporary local IPC endpoints and a freshly initialized data root.

use mpt_core::{CORE_VERSION, Core, Endpoints};
use mpt_protocol::{
    AuthTokenStore, HOST_CONTROL_PROTOCOL_VERSION, MODULE_PROTOCOL_VERSION, connect_with_timeout,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const TEST_TIMEOUT: Duration = Duration::from_secs(20);
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_PROBE_TIMEOUT: Duration = Duration::from_millis(100);

struct PrivateEndpoints {
    endpoints: Endpoints,
    #[cfg(unix)]
    _socket_dir: tempfile::TempDir,
}

impl PrivateEndpoints {
    fn new() -> Self {
        #[cfg(windows)]
        {
            let suffix = unique_pipe_suffix();
            Self {
                endpoints: Endpoints {
                    host: format!("mpt-cli-host-{suffix}"),
                    service: format!("mpt-cli-svc-{suffix}"),
                },
            }
        }
        #[cfg(unix)]
        {
            // Keep socket paths short for macOS's 104-byte sun_path limit and private (0o700).
            let socket_dir = tempfile::Builder::new()
                .prefix("mpt-")
                .tempdir_in("/tmp")
                .expect("create private socket tempdir");
            let endpoints = Endpoints {
                host: socket_dir.path().join("h.sock").to_string_lossy().into_owned(),
                service: socket_dir.path().join("s.sock").to_string_lossy().into_owned(),
            };
            Self {
                endpoints,
                _socket_dir: socket_dir,
            }
        }
    }
}

#[cfg(windows)]
fn unique_pipe_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after unix epoch")
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos:x}-{seq}", std::process::id())
}

struct ShutdownGuard(Core);

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        self.0.cancellation().cancel();
    }
}

async fn wait_until_ready(
    data_root: &Path,
    endpoints: &Endpoints,
    server: &mut JoinHandle<anyhow::Result<()>>,
) {
    let host_store = AuthTokenStore::host_control();
    let service_store = AuthTokenStore::service_manager();

    timeout(READY_TIMEOUT, async {
        loop {
            if server.is_finished() {
                let result = server.await.expect("mpt-core server task panicked");
                panic!("mpt-core exited before becoming ready: {result:?}");
            }

            let tokens_ready = host_store.try_read_token(Some(data_root)).is_some()
                && service_store.try_read_token(Some(data_root)).is_some();
            if tokens_ready {
                let host_ok = connect_with_timeout(&endpoints.host, CONNECT_PROBE_TIMEOUT)
                    .await
                    .is_ok();
                let service_ok = connect_with_timeout(&endpoints.service, CONNECT_PROBE_TIMEOUT)
                    .await
                    .is_ok();
                if host_ok && service_ok {
                    return;
                }
            }

            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("timed out waiting for in-process mpt-core endpoints");
}

async fn run_cli_json(repo_root: &Path, args: &[&str]) -> Value {
    let owned_args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = mpt_cli::run_with_repo_root(&owned_args, repo_root, &mut stdout, &mut stderr).await;
    let out_text = String::from_utf8(stdout).expect("CLI stdout must be valid UTF-8");
    let err_text = String::from_utf8(stderr).expect("CLI stderr must be valid UTF-8");
    assert_eq!(
        code, 0,
        "CLI {args:?} failed with exit code {code}\nstdout:\n{out_text}\nstderr:\n{err_text}"
    );
    assert!(
        err_text.is_empty(),
        "CLI {args:?} wrote unexpected stderr:\n{err_text}"
    );
    serde_json::from_str(&out_text)
        .unwrap_or_else(|err| panic!("CLI {args:?} returned invalid JSON ({err}):\n{out_text}"))
}

fn expected_builtin_tool_count() -> usize {
    if cfg!(target_os = "macos") { 10 } else { 16 }
}

fn expected_unit_ids() -> BTreeSet<&'static str> {
    let mut units = BTreeSet::from([
        "adb-forwarder.service",
        "doubao-agent.controller.service",
        "file-transfer.service",
        "remote-notifications.service",
        "remote-tool-gateway.service",
        "screenease.service",
    ]);
    #[cfg(not(target_os = "macos"))]
    {
        units.extend([
            "input-monitor.service",
            "xbrd.mem.service",
            "xbrd.codex-quota.service",
        ]);
    }
    #[cfg(windows)]
    {
        units.insert("ddns.service");
    }
    units
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_reads_commands_diagnostics_and_services_from_fresh_in_process_core() {
    timeout(TEST_TIMEOUT, async {
        let data_dir = tempfile::tempdir().expect("create temporary data root");
        let data_root = data_dir.path();
        let data_root_arg = data_root.to_string_lossy().into_owned();
        let private = PrivateEndpoints::new();
        let endpoints = &private.endpoints;

        let core = Core::open(data_root.to_path_buf()).expect("open fresh mpt-core");
        let _shutdown_guard = ShutdownGuard(core.clone());
        let mut server = tokio::spawn({
            let core = core.clone();
            let endpoints = endpoints.clone();
            async move { core.serve(endpoints).await }
        });

        wait_until_ready(data_root, endpoints, &mut server).await;

        let commands_json = run_cli_json(
            data_root,
            &[
                "tool",
                "commands",
                "--endpoint-address",
                &endpoints.host,
                "--data-root",
                &data_root_arg,
                "--json",
            ],
        )
        .await;
        let commands = commands_json
            .as_array()
            .expect("tool commands JSON must be an array");
        assert!(!commands.is_empty(), "installed command list must not be empty");

        let mut command_ids = BTreeSet::new();
        for cmd in commands {
            let id = cmd["commandId"].as_str().expect("commandId string");
            let module_id = cmd["moduleId"].as_str().expect("moduleId string");
            let title = cmd["title"].as_str().expect("title string");
            assert!(!id.is_empty());
            assert!(!module_id.is_empty());
            assert!(!title.is_empty());
            assert!(command_ids.insert(id), "duplicate commandId: {id}");
        }
        assert!(
            command_ids.contains("android-tools.notifications.sync-now"),
            "expected built-in notification command in {command_ids:?}"
        );
        let notification_cmd = commands
            .iter()
            .find(|cmd| cmd["commandId"] == "android-tools.notifications.sync-now")
            .expect("notification sync command entry");
        assert_eq!(notification_cmd["moduleId"], "android-tools.notifications");

        let diag = run_cli_json(
            data_root,
            &[
                "diagnostics",
                "--endpoint-address",
                &endpoints.host,
                "--data-root",
                &data_root_arg,
                "--json",
            ],
        )
        .await;
        assert_eq!(diag["mode"], "live");
        assert_eq!(diag["runtime"], "rust");
        assert_eq!(diag["runnerVersion"], CORE_VERSION);
        assert_eq!(diag["hostControlProtocol"], HOST_CONTROL_PROTOCOL_VERSION);
        assert_eq!(diag["moduleProtocol"], MODULE_PROTOCOL_VERSION);
        assert_eq!(
            Path::new(diag["paths"]["root"].as_str().expect("paths.root string")),
            data_root
        );

        let modules = diag["modules"]
            .as_array()
            .expect("diagnostics modules array");
        let builtin_module_count = modules
            .iter()
            .filter(|m| {
                m["moduleId"]
                    .as_str()
                    .is_some_and(|id| !id.starts_with("custom."))
            })
            .count();
        assert_eq!(builtin_module_count, expected_builtin_tool_count());
        assert!(
            modules
                .iter()
                .any(|m| m["moduleId"] == "android-tools.notifications")
        );
        for module in modules {
            assert_eq!(module["enabled"], true);
            assert_eq!(module["state"], "ready");
            assert_eq!(module["transportKind"], "embedded");
            assert_eq!(module["moduleEnabledState"], "enabled");
            assert_eq!(module["toolRuntimeState"], "ready");
        }

        let counts = &diag["counts"];
        assert_eq!(counts["moduleCount"].as_u64(), Some(modules.len() as u64));
        assert_eq!(
            counts["enabledModuleCount"].as_u64(),
            Some(modules.len() as u64)
        );
        assert_eq!(counts["disabledModuleCount"].as_u64(), Some(0));
        assert_eq!(counts["runningModuleCount"].as_u64(), Some(0));
        assert_eq!(counts["degradedModuleCount"].as_u64(), Some(0));
        assert_eq!(counts["errorModuleCount"].as_u64(), Some(0));
        assert_eq!(counts["commandCount"].as_u64(), Some(commands.len() as u64));
        assert_eq!(counts["notificationCount"].as_u64(), Some(0));
        assert_eq!(counts["commandHistoryCount"].as_u64(), Some(0));
        assert!(counts["packageCount"].as_u64().unwrap_or(0) > 0);

        let transports = diag["transports"]
            .as_array()
            .expect("diagnostics transports array");
        assert_eq!(transports.len(), 1);
        assert_eq!(transports[0]["kind"], "embedded");
        assert_eq!(transports[0]["runtimeRegistered"], true);
        assert_eq!(
            transports[0]["moduleCount"].as_u64(),
            Some(modules.len() as u64)
        );

        let services_json = run_cli_json(
            data_root,
            &[
                "service",
                "list",
                "--service-endpoint",
                &endpoints.service,
                "--data-root",
                &data_root_arg,
                "--json",
            ],
        )
        .await;
        let services = services_json
            .as_array()
            .expect("service list JSON must be an array");

        let mut actual_units = BTreeSet::new();
        for unit in services {
            let unit_id = unit["unitId"].as_str().expect("unitId string");
            let generation = unit["generation"].as_u64().expect("generation u64");
            assert!(actual_units.insert(unit_id), "duplicate unitId: {unit_id}");
            assert_eq!(unit["executionMode"], "embedded");
            assert_eq!(unit["pid"], 0);
            assert_eq!(unit["state"], "Inactive");
            assert_eq!(unit["running"], false);
            assert_eq!(unit["autostart"], false);
            assert_eq!(unit["restartCount"], 0);
            assert_eq!(unit["lastError"], "");
            assert_eq!(
                unit["instanceIdentity"],
                format!("embedded:gen={generation}")
            );
        }
        assert_eq!(actual_units, expected_unit_ids());

        let diag_processes = diag["processes"]
            .as_array()
            .expect("diagnostics processes array");
        let proc_by_key: BTreeMap<&str, &Value> = diag_processes
            .iter()
            .map(|proc_info| {
                let key = proc_info["poolKey"].as_str().expect("poolKey string");
                (key, proc_info)
            })
            .collect();
        assert_eq!(proc_by_key.len(), diag_processes.len());
        let proc_keys: BTreeSet<&str> = proc_by_key.keys().copied().collect();
        assert_eq!(proc_keys, actual_units);
        for (unit_id, proc_info) in proc_by_key {
            assert_eq!(proc_info["transportKind"], "embedded", "{unit_id}");
            assert_eq!(proc_info["embedded"], true, "{unit_id}");
            assert_eq!(proc_info["running"], false, "{unit_id}");
            assert_eq!(proc_info["processId"], 0, "{unit_id}");
            assert!(
                proc_info["state"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("inactive")),
                "expected inactive diagnostic state for {unit_id}, got {}",
                proc_info["state"]
            );
        }

        core.cancellation().cancel();
        let serve_result = timeout(SHUTDOWN_TIMEOUT, server)
            .await
            .expect("timed out waiting for mpt-core shutdown")
            .expect("mpt-core server task panicked");
        serve_result.expect("mpt-core serve returned error");
    })
    .await
    .expect("desktop_host read-only integration workflow timed out");
}
