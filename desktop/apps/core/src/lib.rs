//! MyPowerTools resident runtime. Both local gRPC services share the same
//! lifecycle, bounded history and process. Windows and macOS UI live elsewhere.
mod catalog;
mod desktop;
mod commands;
mod diagnostics;
mod host;
mod gateway;
mod journal;
mod persistence;
mod units;
mod runtime;
mod native;
mod module_hotkeys;
mod autostart;
mod secret_test;
#[cfg(any(target_os="macos",test))]
mod mac_hotkeys;
mod notification_events;
mod transfer_events;
#[cfg(any(windows,test))]
mod transfer_companion;
#[cfg(windows)]
mod remap_companion;
#[cfg(windows)]
mod input_events;
mod tool_events;

use futures_util::Stream;
use std::{path::{Path,PathBuf},pin::Pin,sync::{Arc,atomic::AtomicBool}};
use mpt_protocol::host::{HostEvent,LogEntry};
use mpt_storage::Store;
use mpt_supervisor::Supervisor;
use parking_lot::RwLock;
use prost_types::Timestamp;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use catalog::Catalog;
use commands::Commands;
use journal::Journal;

pub const CORE_VERSION:&str=env!("CARGO_PKG_VERSION");
type RpcStream<T> = Pin<Box<dyn Stream<Item=Result<T,tonic::Status>>+Send>>;
fn time(s:&str)->Option<Timestamp>{
  chrono::DateTime::parse_from_rfc3339(s).ok().map(|t|Timestamp{seconds:t.timestamp(),nanos:t.timestamp_subsec_nanos() as i32})
}
fn now()->Timestamp{ std::time::SystemTime::now().into() }

#[derive(Clone)]
pub struct Endpoints{
    pub host:String,
    pub service:String,
}
impl Default for Endpoints{
    fn default()->Self{
        Self{
            host:std::env::var("MPT_HOSTCONTROL_ENDPOINT").or_else(|_|std::env::var("MPT_ENDPOINT_ADDRESS")).unwrap_or_else(|_|mpt_protocol::default_host_control_endpoint()),
            service:std::env::var(mpt_protocol::SERVICE_MANAGER_ENDPOINT_ENV).unwrap_or_else(|_|mpt_protocol::default_service_manager_endpoint()),
        }
    }
}

/// Both server interfaces use clones of this object. No timer wakes an idle
/// core unless there is a scheduled task or an expiring restart policy.
#[derive(Clone)]
pub struct Core{
    root:Arc<PathBuf>,
    store:Arc<Store>,
    catalog:Arc<RwLock<Catalog>>,
    commands:Arc<Commands>,
    supervisor:Supervisor,
    events:Arc<Journal<HostEvent>>,
    logs:Arc<Journal<LogEntry>>,
    mutations:Arc<Mutex<()>>,
    started:Timestamp,
    shutdown:CancellationToken,
    restart:Arc<AtomicBool>,
    hotkeys:Arc<RwLock<Vec<mpt_protocol::host::RuntimeHotkeyDiagnostics>>>,
    bindings_changed:Arc<tokio::sync::Notify>,
    native:bool,
    policy_changed:Arc<tokio::sync::Notify>,
    bridges:tool_events::Bridges,
    launch:Arc<dyn Fn(&str,&str,&str)->anyhow::Result<()>+Send+Sync>,
}

impl Core{
    pub fn open(root:PathBuf)->anyhow::Result<Self>{
        let worker_root=root.clone();
        Self::with_supervisor(root,move|specs|Supervisor::new(specs,move|unit,cancel|
            mpt_tools::run(worker_root.clone(),unit,cancel)))
    }
    pub fn with_supervisor(root:PathBuf,build:impl FnOnce(Vec<mpt_supervisor::UnitSpec>)->Supervisor)->anyhow::Result<Self>{
        let store=Arc::new(Store::new(root.clone()));
        store.ensure_dirs()?;
        std::fs::create_dir_all(root.join("custom-tools"))?;
        let state=store.modules().snapshot()?;
        let mut catalog=Catalog::new(&root,Default::default());
        catalog.disabled=catalog.tools.iter().filter(|t|!state.is_module_enabled(&t.module)).map(|t|t.module.clone()).collect();
        let specs=runtime::specs(&catalog,&root,&store)?;
        let supervisor=build(specs);
        let launch_root=root.clone();
        Ok(Self{
            root:Arc::new(root),store,catalog:Arc::new(RwLock::new(catalog)),commands:Arc::default(),
            events:Journal::new(500,1024*1024),logs:Journal::new(512,512*1024),
            supervisor,mutations:Arc::default(),started:now(),shutdown:CancellationToken::new(),
            restart:Arc::default(),bridges:Default::default(),hotkeys:Arc::default(),bindings_changed:Arc::default(),native:false,policy_changed:Arc::default(),
            launch:Arc::new(move|surface,tool,route|runtime::launch(&launch_root,surface,tool,route)),
        })
    }
    pub fn with_launcher(mut self,launch:impl Fn(&str,&str,&str)->anyhow::Result<()>+Send+Sync+'static)->Self{
        self.launch=Arc::new(launch);
        self
    }
    pub fn cancellation(&self)->CancellationToken{self.shutdown.clone()}
    pub fn data_root(&self)->&Path{&self.root}
    pub fn restart_requested(&self)->bool{self.restart.load(std::sync::atomic::Ordering::Acquire)}
    pub fn activate(&self,surface:&str,tool:&str,route:&str)->anyhow::Result<()>{
        (self.launch)(surface,tool,route)
    }
}
