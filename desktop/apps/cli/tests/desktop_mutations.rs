//! Authenticated CLI mutation test against an in-process `mpt-core` host using isolated IPC.

use mpt_core::{Core, Endpoints};
use mpt_protocol::{AuthTokenStore, DATA_ROOT_ENV, connect_with_timeout};
use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

// Built-in tool present on both Windows and macOS with no background service units.
const TARGET_TOOL: &str = "screenshot";

struct EnvGuard {
    key: &'static str,
    previous: Option<OsString>,
}
impl EnvGuard {
    fn set(key: &'static str, value: &OsStr) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: Called before spawning Tokio worker threads in this single-test binary.
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: Tokio runtime is dropped before EnvGuard restores the environment.
        unsafe {
            match self.previous.take() {
                Some(prev) => std::env::set_var(self.key, prev),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

struct PrivateEndpoints {
    endpoints: Endpoints,
    #[cfg(unix)]
    _socket_dir: tempfile::TempDir,
}
impl PrivateEndpoints {
    fn new() -> Self {
        #[cfg(windows)]
        {
            use std::sync::atomic::{AtomicU64, Ordering};
            use std::time::{SystemTime, UNIX_EPOCH};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let id = format!("{}-{ns:x}-{seq}", std::process::id());
            let host = format!("mpt-cli-mut-host-{id}");
            let service = format!("mpt-cli-mut-svc-{id}");
            Self { endpoints: Endpoints { host, service } }
        }
        #[cfg(unix)]
        {
            let dir = tempfile::Builder::new().prefix("mpt-").tempdir_in("/tmp").unwrap();
            let host = dir.path().join("h.sock").to_string_lossy().into_owned();
            let service = dir.path().join("s.sock").to_string_lossy().into_owned();
            Self { endpoints: Endpoints { host, service }, _socket_dir: dir }
        }
    }
}

struct ShutdownGuard(Core);
impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        self.0.cancellation().cancel();
    }
}

struct Cli<'a> {
    root: &'a Path,
    root_arg: String,
    host: &'a str,
}
impl Cli<'_> {
    async fn call(&self, args: &[&str], with_data_root: bool) -> (i32, String, String) {
        let mut argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        argv.extend(["--endpoint-address".to_owned(), self.host.to_owned()]);
        if with_data_root {
            argv.extend(["--data-root".to_owned(), self.root_arg.clone()]);
        }
        argv.push("--json".to_owned());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = mpt_cli::run_with_repo_root(&argv, self.root, &mut out, &mut err).await;
        (
            code,
            String::from_utf8(out).expect("UTF-8 stdout"),
            String::from_utf8(err).expect("UTF-8 stderr"),
        )
    }
    async fn json(&self, args: &[&str], with_data_root: bool) -> Value {
        let (code, out, err) = self.call(args, with_data_root).await;
        assert_eq!(code, 0, "CLI {args:?} failed ({code})\nstdout:\n{out}\nstderr:\n{err}");
        assert!(err.is_empty(), "CLI {args:?} stderr:\n{err}");
        serde_json::from_str(&out)
            .unwrap_or_else(|e| panic!("CLI {args:?} bad JSON ({e}):\n{out}"))
    }
}

async fn wait_ready(root: &Path, ep: &Endpoints, server: &mut JoinHandle<anyhow::Result<()>>) {
    let (h_store, s_store) = (AuthTokenStore::host_control(), AuthTokenStore::service_manager());
    let probe = Duration::from_millis(100);
    timeout(Duration::from_secs(10), async {
        loop {
            if server.is_finished() {
                panic!("mpt-core exited early: {:?}", server.await.unwrap());
            }
            let tokens = h_store.try_read_token(Some(root)).is_some()
                && s_store.try_read_token(Some(root)).is_some();
            if tokens
                && connect_with_timeout(&ep.host, probe).await.is_ok()
                && connect_with_timeout(&ep.service, probe).await.is_ok()
            {
                return;
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("timed out waiting for in-process mpt-core endpoints");
}

fn find_module<'a>(items: &'a Value, id: &str) -> Option<&'a Value> {
    let arr = items.as_array().expect("module list must be a JSON array");
    arr.iter().find(|m| m["moduleId"].as_str() == Some(id))
}

async fn assert_tool_state(cli: &Cli<'_>, module_id: &str, total: u64, enabled: bool) {
    let (state, avail) = if enabled { ("ready", "available") } else { ("disabled", "disabled") };
    let mod_state = if enabled { "enabled" } else { "disabled" };
    let visible = cli.json(&["module", "list"], false).await;
    match find_module(&visible, module_id) {
        Some(e) if enabled => {
            assert_eq!(e["enabled"], true);
            assert_eq!(e["state"], state);
        }
        None if !enabled => {}
        other => panic!("unexpected module list entry for enabled={enabled}: {other:?}"),
    }
    let all = cli.json(&["module", "list", "--include-disabled"], false).await;
    let entry = find_module(&all, module_id).expect("module missing with --include-disabled");
    assert_eq!(entry["enabled"], enabled);
    assert_eq!(entry["state"], state);
    let tool = cli.json(&["tool", "get", TARGET_TOOL], true).await;
    assert_eq!(tool["state"], state);
    assert_eq!(tool["availability"], avail);
    let diag = cli.json(&["diagnostics"], true).await;
    let (exp_on, exp_off) = if enabled { (total, 0) } else { (total - 1, 1) };
    assert_eq!(diag["mode"], "live");
    assert_eq!(diag["counts"]["moduleCount"].as_u64(), Some(total));
    assert_eq!(diag["counts"]["enabledModuleCount"].as_u64(), Some(exp_on));
    assert_eq!(diag["counts"]["disabledModuleCount"].as_u64(), Some(exp_off));
    assert_eq!(diag["counts"]["runningModuleCount"].as_u64(), Some(0));
    let diag_entry = find_module(&diag["modules"], module_id).expect("diagnostics module");
    assert_eq!(diag_entry["enabled"], enabled);
    assert_eq!(diag_entry["moduleEnabledState"], mod_state);
}

#[test]
fn cli_mutates_settings_with_conflict_check_and_toggles_tool() {
    let data_dir = tempfile::tempdir().expect("create temporary data root");
    // `mpt module` treats `--data-root` as offline mode, so route its token lookup via env.
    let _env = EnvGuard::set(DATA_ROOT_ENV, data_dir.path().as_os_str());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let work = async {
        let root = data_dir.path();
        let private = PrivateEndpoints::new();
        let ep = &private.endpoints;
        let cli = Cli { root, root_arg: root.to_string_lossy().into_owned(), host: &ep.host };
        // Fresh profile keeps all unit autostart flags false; TARGET_TOOL has no service units.
        let core = Core::open(root.to_path_buf()).expect("open fresh mpt-core");
        let _guard = ShutdownGuard(core.clone());
        let mut server = tokio::spawn({
            let (core, ep) = (core.clone(), ep.clone());
            async move { core.serve(ep).await }
        });
        wait_ready(root, ep, &mut server).await;

        let before = cli.json(&["settings", "get", TARGET_TOOL], true).await;
        let module_id = before["moduleId"].as_str().expect("moduleId").to_owned();
        let initial_rev = before["revision"].as_u64().expect("initial revision");
        let rev = initial_rev.to_string();
        let mut set_args = [
            "settings", "set", TARGET_TOOL, "--expected-revision", &rev,
            "--patch", r#"{"scale":1.5}"#,
        ];
        let saved = cli.json(&set_args, true).await;
        let saved_rev = saved["revision"].as_u64().expect("saved revision");
        assert_eq!(saved["moduleId"], module_id);
        assert!(saved_rev > initial_rev);
        assert_eq!(saved["values"]["scale"], 1.5);
        assert_eq!(saved["applyState"], "applied");
        let after_set = cli.json(&["settings", "get", TARGET_TOOL], true).await;
        assert_eq!(after_set["revision"].as_u64(), Some(saved_rev));
        assert_eq!(after_set["values"]["scale"], 1.5);

        set_args[6] = r#"{"scale":2.0}"#;
        let (code, out, err) = cli.call(&set_args, true).await;
        assert_eq!(code, 1);
        assert!(out.is_empty(), "expected empty stdout on conflict:\n{out}");
        assert!(err.contains("MPT_SETTINGS_CONFLICT"), "unexpected stderr:\n{err}");
        let after_conflict = cli.json(&["settings", "get", TARGET_TOOL], true).await;
        assert_eq!(after_conflict["revision"].as_u64(), Some(saved_rev));
        assert_eq!(after_conflict["values"]["scale"], 1.5);

        let baseline = cli.json(&["module", "list"], false).await;
        let total = baseline.as_array().expect("module array").len() as u64;
        assert_eq!(find_module(&baseline, &module_id).expect("target")["enabled"], true);

        for (op, enabled, state) in [("disable", false, "disabled"), ("enable", true, "ready")] {
            let res = cli.json(&["module", op, TARGET_TOOL], false).await;
            assert_eq!(res["moduleId"], module_id);
            assert_eq!(res["enabled"], enabled);
            assert_eq!(res["state"], state);
            assert_tool_state(&cli, &module_id, total, enabled).await;
        }

        core.cancellation().cancel();
        timeout(Duration::from_secs(5), server).await.unwrap().unwrap().unwrap();
    };
    rt.block_on(async { timeout(Duration::from_secs(20), work).await })
        .expect("desktop_mutations integration workflow timed out");
    drop(rt);
}
