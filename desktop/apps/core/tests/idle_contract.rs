//! Supervisor power contract checks for fresh and disabled tools over isolated IPC.
use std::{path::Path, sync::{Arc, atomic::{AtomicUsize, Ordering}}, time::Duration};
use mpt_core::{Core, Endpoints};
use mpt_protocol::host::{
    GetSettingsRequest, ListToolsRequest, PingRequest, QuitRunnerRequest,
    RuntimeDiagnosticsRequest, SetModuleEnabledRequest, UpdateSettingsRequest,
    host_control_client::HostControlClient,
};
use mpt_protocol::service::{self as sm, service_manager_client::ServiceManagerClient};
use mpt_protocol::{AuthTokenStore, BearerTokenClientInterceptor as Auth, json_to_struct};
use mpt_supervisor::Supervisor;
use parking_lot::Mutex;
use serde_json::json;
use tokio::{sync::watch, task::JoinHandle, time::timeout};
use tonic::transport::Channel;
use uuid::Uuid;

const MODULE_ID: &str = "remote-tool-gateway";
const UNIT_ID: &str = "remote-tool-gateway.service";

#[derive(Default)]
struct Counts {
    starts: usize, active: usize, stops: usize, started: Vec<String>, stopped: Vec<String>,
}
struct Guard(String, Arc<Mutex<Counts>>);
impl Drop for Guard {
    fn drop(&mut self) {
        let mut c = self.1.lock();
        c.active = c.active.saturating_sub(1);
        c.stops += 1;
        c.stopped.push(std::mem::take(&mut self.0));
    }
}
#[derive(Clone)]
struct Probe {
    calls: Arc<AtomicUsize>, counts: Arc<Mutex<Counts>>, tx: Arc<watch::Sender<usize>>,
}
impl Probe {
    fn new() -> Self {
        Self { calls: Arc::new(AtomicUsize::new(0)), counts: Arc::default(), tx: Arc::new(watch::channel(0).0) }
    }
    fn enter(&self, unit: String) -> Guard {
        let n = {
            let mut c = self.counts.lock();
            c.starts += 1; c.active += 1; c.started.push(unit.clone()); c.starts
        };
        // start() can return after the worker entered, before wait_started subscribes.
        self.tx.send_replace(n);
        Guard(unit, Arc::clone(&self.counts))
    }
    async fn wait_started(&self, min: usize) {
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|&n| n >= min).await.unwrap();
    }
    fn check(&self, calls: usize, starts: usize, active: usize, stops: usize) {
        let c = self.counts.lock();
        assert_eq!((self.calls.load(Ordering::SeqCst), c.starts, c.active, c.stops), (calls, starts, active, stops));
    }
}

#[tokio::test]
async fn probe_retains_a_start_before_the_first_subscriber() {
    let p = Probe::new();
    let _active = p.enter("test".to_owned());
    timeout(Duration::from_secs(1), p.wait_started(1)).await.expect("lost early start");
}

macro_rules! connect {
    ($root:expr, $addr:expr) => {{
        let (hc, sc) = (channel(&$addr.host).await, channel(&$addr.service).await);
        let h = AuthTokenStore::host_control().try_read_token(Some($root)).unwrap();
        let s = AuthTokenStore::service_manager().try_read_token(Some($root)).unwrap();
        (HostControlClient::with_interceptor(hc, Auth::host_control(h)),
         ServiceManagerClient::with_interceptor(sc, Auth::service_manager(s)))
    }};
    ($root:expr, $addr:expr, $stage:expr, $host_label:expr, $svc_label:expr) => {{
        *$stage.lock() = $host_label;
        let hc = channel(&$addr.host).await;
        *$stage.lock() = $svc_label;
        let sc = channel(&$addr.service).await;
        let h = AuthTokenStore::host_control().try_read_token(Some($root)).unwrap();
        let s = AuthTokenStore::service_manager().try_read_token(Some($root)).unwrap();
        (HostControlClient::with_interceptor(hc, Auth::host_control(h)),
         ServiceManagerClient::with_interceptor(sc, Auth::service_manager(s)))
    }};
}
macro_rules! quit {
    ($core:expr, $host:expr, $server:expr) => {{
        $host.quit_runner(QuitRunnerRequest::default()).await.unwrap();
        $server.await.unwrap().unwrap();
        assert!($core.cancellation().is_cancelled());
    }};
    ($core:expr, $host:expr, $server:expr, $stage:expr, $rpc_label:expr, $srv_label:expr) => {{
        *$stage.lock() = $rpc_label;
        $host.quit_runner(QuitRunnerRequest::default()).await.unwrap();
        *$stage.lock() = $srv_label;
        $server.await.unwrap().unwrap();
        assert!($core.cancellation().is_cancelled());
    }};
}
macro_rules! diag {
    ($host:expr) => { $host.get_runtime_diagnostics(RuntimeDiagnosticsRequest {}).await.unwrap().into_inner() };
}
fn endpoint() -> String {
    let id = format!("mpt-idle-{}", Uuid::new_v4().simple());
    #[cfg(unix)] return format!("/tmp/{id}.sock");
    #[cfg(windows)] id
}
fn unit_op(id: &str) -> sm::UnitOpRequest { sm::UnitOpRequest { unit_id: id.into(), ..Default::default() } }
fn get_unit(id: &str) -> sm::GetUnitRequest { sm::GetUnitRequest { unit_id: id.into() } }
fn assert_disabled(snap: &sm::UnitSnapshot, generation: u64) {
    assert_eq!((snap.state(), snap.generation, snap.pid), (sm::UnitState::Inactive, generation, 0));
    assert!(snap.last_error.contains("disabled"), "{}", snap.last_error);
}
async fn channel(addr: &str) -> Channel {
    for _ in 0..100 {
        if let Ok(c) = mpt_protocol::connect_with_timeout(addr, Duration::from_millis(100)).await {
            return c;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("endpoint not ready");
}
fn spawn_core(root: &Path) -> (Core, Endpoints, JoinHandle<anyhow::Result<()>>, Probe) {
    let probe = Probe::new();
    let p = probe.clone();
    let core = Core::with_supervisor(root.to_path_buf(), move |specs| {
        Supervisor::new(specs, move |unit, stop| {
            p.calls.fetch_add(1, Ordering::SeqCst);
            let p = p.clone();
            async move {
                let _guard = p.enter(unit);
                stop.cancelled().await;
                Ok(())
            }
        })
    })
    .unwrap();
    let addr = Endpoints { host: endpoint(), service: endpoint() };
    let server = tokio::spawn({
        let (c, a) = (core.clone(), addr.clone());
        async move { c.serve(a).await }
    });
    (core, addr, server, probe)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_profile_reconciles_with_zero_workers() {
    timeout(Duration::from_secs(18), async {
        let temp = tempfile::tempdir().unwrap();
        let (core, addr, server, probe) = spawn_core(temp.path());
        let (mut host, mut svc) = connect!(temp.path(), addr);

        assert_eq!(host.ping(PingRequest::default()).await.unwrap().get_ref().state, "running");
        let reloaded = svc.reload(sm::ReloadRequest::default()).await.unwrap().into_inner();
        let units = svc.list_units(sm::ListUnitsRequest::default()).await.unwrap().into_inner().units;
        assert!(!units.is_empty() && reloaded.unit_count as usize == units.len());
        for u in &units {
            assert!(!u.autostart && u.state() == sm::UnitState::Inactive, "{}", u.unit_id);
            assert_eq!((u.generation, u.pid), (0, 0), "{}", u.unit_id);
        }
        let d = diag!(host);
        let n = d.counts.unwrap();
        assert_eq!((n.running_module_count, n.disabled_module_count), (0, 0));
        assert_eq!((n.error_module_count, n.degraded_module_count), (0, 0));
        assert_eq!(d.processes.len(), units.len());
        assert!(d.processes.iter().all(|p| p.state == "inactive" && p.start_count == 0));
        probe.check(0, 0, 0, 0);

        quit!(core, host, server);
        probe.check(0, 0, 0, 0);
    }).await.expect("fresh profile idle contract timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_stops_started_worker_and_stays_down_across_restart() {
    let stage = Arc::new(Mutex::new("init"));
    timeout(Duration::from_secs(24), async {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        *stage.lock() = "spawn_core_1";
        let (core, addr, server, probe) = spawn_core(root);
        let (mut host, mut svc) = connect!(root, addr, stage, "connect_1_host", "connect_1_service");

        *stage.lock() = "start_1";
        let s = svc.start(unit_op(UNIT_ID)).await.unwrap().into_inner();
        assert_eq!((s.state(), s.execution_mode.as_str(), s.pid, s.generation), (sm::UnitState::Active, "embedded", 0, 1));
        *stage.lock() = "wait_started_1";
        probe.wait_started(1).await;
        probe.check(1, 1, 1, 0);
        assert_eq!(probe.counts.lock().started.as_slice(), [UNIT_ID]);

        *stage.lock() = "set_module_enabled_false";
        let off = SetModuleEnabledRequest { module_id: MODULE_ID.into(), enabled: false };
        host.set_module_enabled(off).await.unwrap();
        *stage.lock() = "get_unit_stopped";
        let stopped = svc.get_unit(get_unit(UNIT_ID)).await.unwrap().into_inner();
        assert_eq!((stopped.state(), stopped.generation, stopped.pid), (sm::UnitState::Inactive, 1, 0));
        probe.check(1, 1, 0, 1);
        assert_eq!(probe.counts.lock().stopped.as_slice(), [UNIT_ID]);

        *stage.lock() = "diagnostics_1";
        let d = diag!(host);
        let n = d.counts.unwrap();
        assert_eq!((n.disabled_module_count, n.running_module_count), (1, 0));
        assert_eq!(d.processes.iter().find(|p| p.pool_key == UNIT_ID).unwrap().state, "inactive");
        *stage.lock() = "list_tools_enabled";
        let on = host.list_tools(ListToolsRequest { include_disabled: false }).await.unwrap();
        assert!(!on.into_inner().tools.iter().any(|t| t.tool_id == MODULE_ID));
        *stage.lock() = "list_tools_all";
        let all = host.list_tools(ListToolsRequest { include_disabled: true }).await.unwrap();
        assert_eq!(all.into_inner().tools.iter().find(|t| t.tool_id == MODULE_ID).unwrap().state, "disabled");

        *stage.lock() = "start_disabled_1";
        assert_disabled(&svc.start(unit_op(UNIT_ID)).await.unwrap().into_inner(), 1);
        probe.check(1, 1, 0, 1);

        *stage.lock() = "get_settings_desktop";
        let rev = host.get_settings(GetSettingsRequest { module_id: "desktop".into() }).await.unwrap().into_inner().revision;
        let patch = json_to_struct(&json!({ "autostart": { UNIT_ID: true } }));
        *stage.lock() = "update_settings_desktop";
        host.update_settings(UpdateSettingsRequest {
            module_id: "desktop".into(), expected_revision: rev, patch: Some(patch),
        }).await.unwrap();
        quit!(core, host, server, stage, "quit_1_rpc", "quit_1_server");

        *stage.lock() = "spawn_core_2";
        let (core, addr, server, probe) = spawn_core(root);
        let (mut host, mut svc) = connect!(root, addr, stage, "connect_2_host", "connect_2_service");

        *stage.lock() = "reload_2";
        svc.reload(sm::ReloadRequest::default()).await.unwrap();
        *stage.lock() = "get_unit_2";
        let unit = svc.get_unit(get_unit(UNIT_ID)).await.unwrap().into_inner();
        assert!(unit.autostart && unit.state() == sm::UnitState::Inactive);
        assert_eq!((unit.generation, unit.pid), (0, 0));
        *stage.lock() = "start_disabled_2";
        assert_disabled(&svc.start(unit_op(UNIT_ID)).await.unwrap().into_inner(), 0);
        *stage.lock() = "diagnostics_2";
        let n = diag!(host).counts.unwrap();
        assert_eq!((n.disabled_module_count, n.running_module_count), (1, 0));
        probe.check(0, 0, 0, 0);

        quit!(core, host, server, stage, "quit_2_rpc", "quit_2_server");
    })
    .await
    .unwrap_or_else(|_| panic!("disable worker contract timed out at stage: {}", *stage.lock()));
}
