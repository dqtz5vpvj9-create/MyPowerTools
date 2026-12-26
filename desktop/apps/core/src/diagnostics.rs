use crate::{CORE_VERSION,Core,now,time,runtime::policy,units::failure,persistence::{stats,stamp}};
use mpt_protocol::host::*;
use mpt_supervisor::{RestartPolicy,UnitState};
use serde_json::json;
use tonic::Status;
use std::time::{Duration,SystemTime};

impl Core{
    pub(crate) async fn restore_policies(&self)->Result<Option<Duration>,Status>{
        let _gate=self.mutations.lock().await;
        let (expired,active)=self.disk(|s|{
            let policies=s.process_policies();
            let expired=policies.expire(&chrono::Utc::now().to_rfc3339(),"mpt-core")?;
            Ok((expired,policies.current_policies()?))
        }).await?;
        for expired in expired.iter().filter(|p|p.transport_kind=="embedded"){
            if self.supervisor.snapshot(&expired.pool_key).is_ok(){
                self.supervisor.set_restart_policy(&expired.pool_key,policy(&expired.pool_key)).await.map_err(failure)?;
                self.events.publish("runner","runtime.process.policy",json!({"poolKey":expired.pool_key,"restartPolicy":"automatic"}));
            }
        }
        let mut nearest:Option<Duration>=None;
        for p in active.iter().filter(|p|p.transport_kind=="embedded"&&p.restart_policy=="paused"){
            if self.supervisor.snapshot(&p.pool_key).is_err(){continue}
            self.supervisor.set_restart_policy(&p.pool_key,RestartPolicy::never()).await.map_err(failure)?;
            if let Some(t)=p.expires_at.as_deref().and_then(time).and_then(|t|SystemTime::try_from(t).ok()){
                let wait=t.duration_since(SystemTime::now()).unwrap_or_default().max(Duration::from_millis(50));
                nearest=Some(nearest.map_or(wait,|old|old.min(wait)));
            }
        }
        Ok(nearest)
    }
    pub(crate) async fn watch_policies(&self){
        loop{
            let signal=self.policy_changed.notified();
            let delay=match self.restore_policies().await{
                Ok(delay)=>delay,
                Err(e)=>{self.logs.log("runner","error",&e.to_string());None}
            };
            tokio::select!{
                _=self.shutdown.cancelled()=>return,
                _=signal=>{},
                _=async {if let Some(d)=delay{tokio::time::sleep(d).await}else{std::future::pending().await}}=>{}
            }
        }
    }
    pub(crate) async fn set_policy(&self,q:SetRuntimeProcessRestartPolicyRequest)->Result<RuntimeProcessPolicyResult,Status>{
        let _gate=self.mutations.lock().await;
        if q.transport_kind!="embedded"{return Err(Status::invalid_argument("expected an embedded service"))}
        let unit=self.supervisor.snapshot(&q.pool_key).map_err(failure)?;
        if q.reason.len()>1024||q.source.len()>128{return Err(Status::invalid_argument("policy metadata too long"))}
        let expires=if q.paused{q.expires_at}else{None};
        let mut response=RuntimeProcessPolicyResult{success:true,transport_kind:q.transport_kind,pool_key:q.pool_key.clone(),
            state:unit.state.as_str().into(),restart_policy:if q.paused{"paused"}else{"automatic"}.into(),
            message:String::new(),module_ids:vec![module(&unit.tool_id)],expires_at:expires};
        let record=mpt_storage::RuntimeProcessPolicyResult{
            success:true,transport_kind:response.transport_kind.clone(),pool_key:q.pool_key.clone(),
            state:response.state.clone(),restart_policy:response.restart_policy.clone(),
            message:String::new(),module_ids:response.module_ids.clone(),expires_at:expires.map(stamp).transpose()?,
        };
        self.disk(move|s|s.process_policies().record(&record,&q.reason,&q.source,record.expires_at.as_deref())).await?;
        let updated=self.supervisor.set_restart_policy(&q.pool_key,if q.paused{RestartPolicy::never()}else{policy(&q.pool_key)}).await.map_err(failure)?;
        response.state=updated.state.as_str().into();
        self.policy_changed.notify_one();
        self.events.publish("runner","runtime.process.policy",json!({"poolKey":q.pool_key,"restartPolicy":response.restart_policy}));
        Ok(response)
    }
    pub(crate) async fn diagnostics(&self)->Result<RuntimeDiagnostics,Status>{
        let policies=self.disk(|s|s.process_policies().snapshot()).await?;
        let mut processes=vec![];
        let catalog=self.catalog.read();
        let units=self.supervisor.list();
        for u in &units{
            let saved=policies.policies.iter().find(|p|p.transport_kind=="embedded"&&p.pool_key==u.unit_id);
            processes.push(RuntimeProcessDiagnostics{transport_kind:"embedded".into(),pool_key:u.unit_id.clone(),
                process_id:u.pid,state:u.state.as_str().into(),start_count:u.generation.min(u32::MAX as u64) as u32,
                restart_limit:u.restart_policy.max_restarts,module_ids:vec![module(&u.tool_id)],
                last_started_at:u.started_at.as_deref().and_then(time),
                restart_policy:saved.map(|p|p.restart_policy.clone()).unwrap_or_else(||"automatic".into()),
                policy_reason:saved.map(|p|p.reason.clone()).unwrap_or_default(),
                policy_expires_at:saved.and_then(|p|p.expires_at.as_deref()).and_then(time),
                last_stderr:u.last_error.clone().unwrap_or_default(),..Default::default()})
        }
        let (recent_commands,history)=self.commands.history();
        let notifications=stats(self.store.notifications().stats());
        let mut counts=RuntimeCountDiagnostics{package_count:catalog.packages(true).len() as u32,
            module_count:catalog.tools.len() as u32,command_count:catalog.visible(false).map(|t|t.commands.len() as u32).sum(),
            command_history_count:history.retained_count,notification_count:notifications.retained_count,..Default::default()};
        let modules=catalog.visible(true).map(|t|{
            let mut state=catalog.state(t);
            let enabled=catalog.enabled(t);
            if enabled{
                counts.enabled_module_count+=1;
                let mut relevant=units.iter().filter(|u|u.tool_id==t.id);
                if relevant.clone().any(|u|u.state==UnitState::Failed){state="error".into();counts.error_module_count+=1}
                else if relevant.clone().any(|u|u.state==UnitState::Degraded){state="degraded".into();counts.degraded_module_count+=1}
                else if relevant.any(|u|u.state==UnitState::Active){state="running".into();counts.running_module_count+=1}
            }else{counts.disabled_module_count+=1}
            RuntimeModuleDiagnostics{module_id:t.module.clone(),package_id:t.package.clone(),display_name:t.title.clone(),
                state:state.clone(),enabled,transport_kind:"embedded".into(),summary:t.description.clone(),supervisor_state:state.clone(),
                module_enabled_state:if enabled{"enabled"}else{"disabled"}.into(),tool_runtime_state:state,..Default::default()}
        }).collect();
        let process_policy_history=policies.history.into_iter().map(|h|RuntimeProcessPolicyHistoryEntry{
            revision:h.revision,time:time(&h.time),transport_kind:h.transport_kind,pool_key:h.pool_key,restart_policy:h.restart_policy,
            reason:h.reason,source:h.source,module_ids:h.module_ids,expires_at:h.expires_at.as_deref().and_then(time)
        }).collect();
        let paths=self.store.paths();
        let rid=format!("{}-{}",if cfg!(windows){"win"}else if cfg!(target_os="macos"){"osx"}else{"linux"},
            if cfg!(target_arch="aarch64"){"arm64"}else{"x64"});
        let sample=mpt_protocol::resource_sample::sample_current_process();
        Ok(RuntimeDiagnostics{
            core_resources:Some(RuntimeResourceSample{
                pid:sample.pid,private_bytes:sample.private_bytes,resident_bytes:sample.resident_bytes,
                cpu_time_us:sample.cpu_time_us,physical_footprint_bytes:sample.physical_footprint_bytes,
            }),
            runner_version:CORE_VERSION.into(),host_control_protocol_version:mpt_protocol::HOST_CONTROL_PROTOCOL_VERSION.into(),
            module_protocol_version:mpt_protocol::MODULE_PROTOCOL_VERSION.into(),platform_rid:rid,os_description:std::env::consts::OS.into(),
            process_architecture:std::env::consts::ARCH.into(),started_at:Some(self.started),collected_at:Some(now()),
            current_event_seq:self.events.seq(),paths:Some(RuntimePathDiagnostics{
                root:paths.root.display().to_string(),settings:paths.settings.display().to_string(),logs:paths.logs.display().to_string(),
                state:paths.state.display().to_string(),packages:paths.packages.display().to_string(),
                package_root:std::env::current_exe().ok().and_then(|p|p.parent().map(|p|p.display().to_string())).unwrap_or_default()}),
            transports:vec![RuntimeTransportDiagnostics{kind:"embedded".into(),runtime_registered:true,module_count:counts.module_count}],
            counts:Some(counts),modules,recent_commands,processes,process_policy_history,command_history_buffer:Some(history),
            notification_history_buffer:Some(notifications),hotkeys:self.hotkeys.read().clone(),..Default::default()
        })
    }
}
pub(crate) fn module(id:&str)->String{mpt_catalog::find(id).map(|t|t.module.clone()).unwrap_or_else(||id.into())}
