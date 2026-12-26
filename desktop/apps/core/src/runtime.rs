use crate::{Core,Endpoints,CORE_VERSION,catalog::Catalog,units::Units};
use anyhow::{Context,Result,ensure};
use mpt_protocol::{AuthTokenStore,BearerTokenServerInterceptor as Auth,host::host_control_server::HostControlServer,service::service_manager_server::ServiceManagerServer};
use mpt_storage::Store;
use mpt_supervisor::{RestartPolicy,UnitSpec};
use serde_json::json;
use std::{path::Path,time::Duration};
use tonic::transport::Server;

pub(crate) fn policy(id:&str)->RestartPolicy{
    match id{
        "ddns.service"=>RestartPolicy::new(5,Duration::from_secs(10)),
        "doubao-agent.controller.service"=>RestartPolicy::new(4,Duration::from_secs(2)),
        _=>RestartPolicy::new(5,Duration::from_secs(2)),
    }
}

fn legacy_unit_autostart(root:&Path,unit:&str)->Option<bool>{
    let dir=root.join("ServiceManager").join("units");
    let candidates=[dir.join(format!("{unit}.json")),dir.join(format!("{unit}.service.json"))];
    for path in candidates{
        let Ok(raw)=std::fs::read_to_string(&path) else{continue};
        let trimmed=raw.trim_start_matches('\u{feff}');
        let Ok(serde_json::Value::Object(map))=serde_json::from_str::<serde_json::Value>(trimmed) else{continue};
        if map.get("enabled").and_then(|v|v.as_bool())==Some(false){
            return Some(false);
        }
        if let Some(flag)=map.get("autostart").and_then(|v|v.as_bool()){
            return Some(flag);
        }
    }
    None
}

pub(crate) fn specs(catalog:&Catalog,root:&Path,store:&Store)->Result<Vec<UnitSpec>>{
    // Priority: explicit desktop.settings.json override -> legacy ServiceManager/units/*.service.json
    // -> tool-specific configured state.
    let settings=store.get_settings("desktop")?;
    let startup=settings.values.get("autostart");
    let should_start=|id:&str,configured:bool|
        startup.and_then(|v|v.get(id)).and_then(|v|v.as_bool())
            .or_else(||legacy_unit_autostart(root,id))
            .unwrap_or(configured);
    let mut specs=vec![];
    for t in catalog.visible(true){
        for unit in &t.units{
            let timeout=match unit.as_str(){"adb-forwarder.service"=>8,"doubao-agent.controller.service"=>10,_=>5};
            let configured=match t.id.as_str(){
                "remote-notifications"=>mpt_tools::notification_root(root).join("settings.json").is_file(),
                "file-transfer"=>[
                    "state/tools/file-transfer/preferences.json",
                    "tools/file-transfer/preferences.json",
                    "file-transfer/preferences.json",
                    "state/tools/file-transfer/settings.json",
                ].iter().any(|file|root.join(file).is_file())
                    ||store.paths().module_settings_path(&t.module).is_ok_and(|path|path.is_file()),
                "input-monitor"=>[
                    "state/tools/input-monitor/settings.json",
                    "state/tools/input-monitor/input-monitor.db",
                    "tools/input-monitor/settings.json",
                    "tools/input-monitor/input-monitor.db",
                    "input-monitor/settings.json",
                    "input-monitor/input-monitor.db",
                ].iter().any(|file|root.join(file).is_file())
                    ||store.paths().module_settings_path(&t.module).is_ok_and(|path|path.is_file()),
                _=>root.join("state/tools").join(&t.id).join("settings.json").is_file()
                    ||store.paths().module_settings_path(&t.module).is_ok_and(|path|path.is_file()),
            };
            specs.push(UnitSpec::embedded(unit.clone(),t.id.clone(),t.title.clone())
                .with_autostart(should_start(unit,configured)).with_enabled(catalog.enabled(t))
                .with_version(t.version.clone()).with_restart_policy(policy(unit))
                .with_stop_timeout(Duration::from_secs(timeout)));
        }
    }
    #[cfg(windows)]
    {
        let id="ddns.service";
        let configured=["ddns/ddns-config.json","state/tools/ddns/ddns-config.json","tools/ddns/ddns-config.json","ddns-config.json"]
            .iter().any(|file|root.join(file).is_file());
        specs.push(UnitSpec::embedded(id,"ddns","动态域名更新").with_version(CORE_VERSION)
            .with_autostart(should_start(id,configured)).with_restart_policy(policy(id)));
    }
    Ok(specs)
}

pub(crate) fn launch(root:&Path,surface:&str,tool:&str,route:&str)->Result<()>{
    let exe=std::env::current_exe()?.with_file_name(format!("MyPowerTools{}",std::env::consts::EXE_SUFFIX));
    ensure!(exe.is_file(),"desktop executable missing");
    let mut proc=std::process::Command::new(exe);
    proc.env("MPT_DATA_ROOT",root);
    if !surface.is_empty(){proc.arg("--surface").arg(surface);}
    if !tool.is_empty(){proc.arg("--tool").arg(tool);}
    if !route.is_empty(){proc.arg("--route").arg(route);}
    let mut desktop=proc.spawn().context("open desktop")?;
    std::thread::Builder::new().name("window-exit".into()).spawn(move||{let _=desktop.wait();})?;
    Ok(())
}

impl Core{
    pub async fn serve(&self,addresses:Endpoints)->Result<()>{
        let lock=std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(self.root.join("state/rust-core.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock).context("another MyPowerTools core owns this profile")?;
        let host_secret=AuthTokenStore::host_control().get_or_create_token(Some(&self.root))?;
        let svc_secret=AuthTokenStore::service_manager().get_or_create_token(Some(&self.root))?;
        // Acquire both OS endpoints before activating any background units.
        let hosts=mpt_protocol::incoming(&addresses.host)?;
        let services=mpt_protocol::incoming(&addresses.service)?;
        let host=HostControlServer::with_interceptor(self.clone(),Auth::host_control(host_secret));
        let units=Units{supervisor:self.supervisor.clone(),shutdown:self.shutdown.clone()};
        let service=ServiceManagerServer::with_interceptor(units,Auth::service_manager(svc_secret));
        #[cfg(windows)]
        let _shell=if self.native{Some(self.native_windows()?)}else{None};
        #[cfg(target_os="macos")]
        let mac_keys=self.native.then(||tokio::spawn(crate::mac_hotkeys::sync(self.clone())));
        let token=self.shutdown.clone();
        self.attach_gateway().await?;
        #[cfg(windows)]
        let transfer_companion = self.native.then(||tokio::spawn(crate::transfer_companion::supervise(
            self.root.as_ref().clone(), addresses.host.clone(), token.clone(),
        )));
        #[cfg(windows)]
        let remap_companion = self.native.then(||tokio::spawn(crate::remap_companion::supervise(
            self.root.as_ref().clone(),token.clone(),
        )));
        let h=Server::builder().max_concurrent_streams(128).add_service(host)
            .serve_with_incoming_shutdown(hosts,token.clone().cancelled_owned());
        let s=Server::builder().max_concurrent_streams(128).add_service(service)
            .serve_with_incoming_shutdown(services,token.clone().cancelled_owned());
        let core=self.clone();
        let background=tokio::spawn(async move{
            if let Err(e)=core.restore_policies().await{
                core.logs.log("runner","error",&e.to_string());
                return
            }
            if let Err(e)=core.supervisor.reconcile().await{core.logs.log("runner","error",&e.to_string());}
            core.watch_policies().await;
        });
        let core=self.clone();
        let transfers=tokio::spawn(crate::transfer_events::forward(self.clone()));
        let worker_events=tokio::spawn(async move{
            if let Ok(mut sub)=core.supervisor.subscribe_events(0,None,None,core.shutdown.clone()){
                while let Some(item)=sub.next().await{
                    if let mpt_supervisor::EventItem::Event(e)=item{
                        if matches!(e.tool_id.as_str(),"input-monitor"|"remote-notifications") &&
                        core.supervisor.list().iter().any(|s|s.unit_id==e.unit_id && matches!(s.state,
                            mpt_supervisor::UnitState::Active|mpt_supervisor::UnitState::Activating|mpt_supervisor::UnitState::Degraded)){
                        core.watch_tool(&e.tool_id);
                    }
                    core.events.publish(&e.tool_id,"service.changed",json!({"unitId":e.unit_id,"kind":e.event_type.as_str(),"seq":e.seq}));
                    }
                }
            }
        });
        self.events.publish("runner","registry.loaded",json!({"version":CORE_VERSION}));
        self.logs.log("runner","info","MyPowerTools core started");
        let servers=async{tokio::try_join!(h,s).map(|_|())};
        tokio::pin!(servers);
        // A client can leave a stream open. Bound the graceful drain without
        // shortening service-specific cancellation deadlines.
        let result=tokio::select!{
            r=&mut servers=>r,
            _=token.cancelled()=>tokio::time::timeout(Duration::from_secs(2),&mut servers).await.unwrap_or(Ok(()))
        };
        token.cancel();
        #[cfg(windows)]
        if let Some(task) = transfer_companion { let _ = task.await; }
        #[cfg(windows)]
        if let Some(task) = remap_companion { let _ = task.await; }
        #[cfg(target_os="macos")]
        if let Some(task)=mac_keys{let _=task.await;}
        background.abort();
        let _=background.await;
        let _=worker_events.await;
        let _=transfers.await;
        self.finish_bridges().await;
        let stopped=self.supervisor.shutdown_and_stop_all().await;
        self.detach_gateway().await;
        stopped?;
        drop(lock);
        result?;
        Ok(())
    }
}
