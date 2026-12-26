use crate::{Core,CORE_VERSION,RpcStream,catalog::Catalog,commands,diagnostics::module,units::failure};
use mpt_protocol::{host::{*,host_control_server::HostControl},struct_to_json};
use serde_json::{Value,json};
use std::sync::atomic::Ordering;
use tonic::{Request,Response,Status};

type Reply<T>=Result<Response<T>,Status>;
fn response<T>(value:T)->Reply<T>{Ok(Response::new(value))}
fn empty()->Reply<()>{response(())}

#[tonic::async_trait]
impl HostControl for Core{
    type TailLogsStream=RpcStream<LogEntry>;
    type SubscribeHostEventsStream=RpcStream<HostEvent>;
    type ExecuteCommandStreamStream=RpcStream<CommandExecutionEvent>;

    async fn ping(&self,_:Request<PingRequest>)->Reply<PingResponse>{
        response(PingResponse{runner_version:CORE_VERSION.into(),state:"running".into()})
    }
    async fn get_dashboard_snapshot(&self,_:Request<DashboardSnapshotRequest>)->Reply<DashboardSnapshot>{
        let event_seq=self.events.seq();
        let catalog=self.catalog.read();
        let cards=catalog.visible(false).map(|t|ModuleCard{
            module_id:t.module.clone(),package_id:t.package.clone(),title:t.title.clone(),state:catalog.state(t),
            summary:t.description.clone(),actions:vec![QuickAction{title:"打开".into(),target:Some(quick_action::Target::Navigation(
                NavigationTarget{tool_id:t.id.clone(),route_id:t.primary.clone(),route_args:None})),..Default::default()}],
            ..Default::default()
        }).collect();
        let alerts=self.supervisor.list().into_iter().filter(|u|u.enabled&&matches!(u.state,mpt_supervisor::UnitState::Failed|mpt_supervisor::UnitState::Degraded))
            .map(|u|HostAlert{id:u.unit_id,level:"warning".into(),title:u.display_name,body:u.last_error.unwrap_or(u.readiness.message)}).collect();
        response(DashboardSnapshot{cards,alerts,event_seq})
    }
    async fn list_tools(&self,r:Request<ListToolsRequest>)->Reply<ListToolsResponse>{
        let catalog=self.catalog.read();
        let tools=catalog.visible(r.get_ref().include_disabled).map(|t|catalog.descriptor(t)).collect();
        response(ListToolsResponse{tools})
    }
    async fn get_tool(&self,r:Request<GetToolRequest>)->Reply<ToolDescriptor>{
        let catalog=self.catalog.read();
        let tool=catalog.tool(&r.get_ref().tool_id)?;
        response(catalog.descriptor(&tool))
    }
    async fn refresh_tools(&self,_:Request<RefreshToolsRequest>)->Reply<ListToolsResponse>{
        self.refresh_panels().await?;
        self.list_tools(Request::new(ListToolsRequest{include_disabled:true})).await
    }
    async fn publish_tool_event(&self,r:Request<PublishToolEventRequest>)->Reply<PublishToolEventResponse>{
        let q=r.into_inner();
        let tool=self.catalog.read().tool(&q.tool_id)?;
        if !mpt_catalog::safe_id(&q.topic)||q.payload_json.len()>65536{
            return Err(Status::invalid_argument("invalid event topic or oversized payload"));
        }
        let payload:Value=if q.payload_json.is_empty(){json!({})}else{
            serde_json::from_str(&q.payload_json).map_err(|_|Status::invalid_argument("invalid JSON"))?
        };
        if !payload.is_object(){return Err(Status::invalid_argument("event payload must be an object"))}
        if q.topic=="notification.published"||q.topic=="notification.received"{
            let get=|key:&str|payload[key].as_str().unwrap_or_default();
            self.store.notifications().publish(&tool.module,get("level"),get("title"),get("body"));
        }
        let event_seq=self.events.publish(&tool.module,&q.topic,payload);
        response(PublishToolEventResponse{event_seq})
    }
    async fn list_packages(&self,r:Request<ListPackagesRequest>)->Reply<ListPackagesResponse>{
        response(ListPackagesResponse{packages:self.catalog.read().packages(r.get_ref().include_disabled)})
    }
    async fn install_package(&self,r:Request<InstallPackageRequest>)->Reply<PackageOperationResult>{
        response(self.package("install",r.into_inner().source_directory).await?)
    }
    async fn repair_package(&self,r:Request<PackageOperationRequest>)->Reply<PackageOperationResult>{
        response(self.package("repair",r.into_inner().package_id).await?)
    }
    async fn uninstall_package(&self,r:Request<PackageOperationRequest>)->Reply<PackageOperationResult>{
        response(self.package("uninstall",r.into_inner().package_id).await?)
    }
    async fn rollback_package(&self,r:Request<PackageOperationRequest>)->Reply<PackageOperationResult>{
        response(self.package("rollback",r.into_inner().package_id).await?)
    }
    async fn list_modules(&self,r:Request<ListModulesRequest>)->Reply<ListModulesResponse>{
        let catalog=self.catalog.read();
        response(ListModulesResponse{modules:catalog.visible(r.get_ref().include_disabled).map(|t|catalog.module(t)).collect()})
    }
    async fn get_runtime_diagnostics(&self,_:Request<RuntimeDiagnosticsRequest>)->Reply<RuntimeDiagnostics>{
        response(self.diagnostics().await?)
    }
    async fn restart_runtime_process(&self,r:Request<RestartRuntimeProcessRequest>)->Reply<RuntimeProcessRestartResult>{
        let q=r.into_inner();
        if q.transport_kind!="embedded"{return Err(Status::invalid_argument("unknown transport"))}
        let unit=self.supervisor.restart(&q.pool_key).await.map_err(failure)?;
        let success=unit.state.is_live();
        self.events.publish("runner","runtime.process.restart",json!({"poolKey":unit.unit_id,"generation":unit.generation}));
        response(RuntimeProcessRestartResult{success,transport_kind:q.transport_kind,pool_key:q.pool_key,
            module_ids:vec![module(&unit.tool_id)],state:unit.state.as_str().into(),message:unit.last_error.unwrap_or_default()})
    }
    async fn set_runtime_process_restart_policy(&self,r:Request<SetRuntimeProcessRestartPolicyRequest>)->Reply<RuntimeProcessPolicyResult>{
        response(self.set_policy(r.into_inner()).await?)
    }
    async fn set_module_enabled(&self,r:Request<SetModuleEnabledRequest>)->Reply<ModuleDetail>{
        response(self.module_state(r.into_inner()).await?)
    }
    async fn get_module_detail(&self,r:Request<GetModuleDetailRequest>)->Reply<ModuleDetail>{
        let catalog=self.catalog.read();
        let tool=catalog.tool(&r.get_ref().module_id)?;
        response(catalog.detail(&tool))
    }
    async fn list_commands(&self,r:Request<ListCommandsRequest>)->Reply<ListCommandsResponse>{
        response(ListCommandsResponse{commands:self.catalog.read().commands(&r.get_ref().query)})
    }
    async fn execute_command(&self,r:Request<ExecuteCommandRequest>)->Reply<CommandExecutionResponse>{
        response(commands::finish(self.dispatch(r.into_inner())?).await?)
    }
    async fn execute_command_stream(&self,r:Request<ExecuteCommandRequest>)->Reply<Self::ExecuteCommandStreamStream>{
        let mut q=r.into_inner();
        normalize_invocation(&mut q);
        let invocation_id=q.invocation_id.clone();
        let command_id=q.command_id.clone();
        let pending=self.dispatch(q)?;
        let stream=async_stream::try_stream!{
            yield CommandExecutionEvent{invocation_id:invocation_id.clone(),command_id:command_id.clone(),state:"running".into(),sequence:1,..Default::default()};
            let result=commands::finish(pending).await?;
            yield CommandExecutionEvent{invocation_id,command_id,state:result.state.clone(),message:result.error_message.clone(),
                sequence:2,terminal:true,final_response:Some(result)};
        };
        response(Box::pin(stream))
    }
    async fn cancel_command(&self,r:Request<CancelCommandRequest>)->Reply<CancelCommandResponse>{
        response(self.commands.cancel(r.into_inner().invocation_id))
    }
    async fn list_broker_audit(&self,r:Request<ListBrokerAuditRequest>)->Reply<ListBrokerAuditResponse>{
        response(self.audit(r.into_inner()).await?)
    }
    async fn list_notifications(&self,r:Request<ListNotificationsRequest>)->Reply<ListNotificationsResponse>{
        response(self.list_notes(r.into_inner())?)
    }
    async fn set_notification_read_state(&self,r:Request<SetNotificationReadStateRequest>)->Reply<SetNotificationReadStateResponse>{
        response(self.set_read(r.into_inner()).await?)
    }
    async fn get_settings_schema(&self,r:Request<GetSettingsSchemaRequest>)->Reply<SettingsSchema>{
        let key=self.settings_key(&r.get_ref().module_id)?;
        let schema=self.catalog.read().tool(&key).map(|t|t.schema.clone())
            .unwrap_or_else(|_|json!({"type":"object","properties":{}}));
        response(SettingsSchema{module_id:key,schema_json:schema.to_string()})
    }
    async fn get_settings(&self,r:Request<GetSettingsRequest>)->Reply<SettingsSnapshot>{
        response(self.read_settings(&r.get_ref().module_id).await?)
    }
    async fn update_settings(&self,r:Request<UpdateSettingsRequest>)->Reply<SettingsSnapshot>{
        response(self.patch_settings(r.into_inner()).await?)
    }
    async fn tail_logs(&self,r:Request<TailLogsRequest>)->Reply<Self::TailLogsStream>{
        let q=r.into_inner();
        let last=if q.cursor.is_empty(){0}else{q.cursor.parse().map_err(|_|Status::invalid_argument("invalid log cursor"))?};
        response(self.logs.stream(last,self.shutdown.clone(),move|l|q.module_id.is_empty()||q.module_id==l.module_id))
    }
    async fn subscribe_host_events(&self,r:Request<HostEventsRequest>)->Reply<Self::SubscribeHostEventsStream>{
        response(self.events.stream(r.get_ref().last_event_seq,self.shutdown.clone(),|_|true))
    }
    async fn open_shell(&self,r:Request<OpenShellRequest>)->Reply<()>{
        let q=r.into_inner();
        let (tool,route)=q.navigation.map(|n|(n.tool_id,n.route_id)).unwrap_or((q.target_id,String::new()));
        if [&q.surface,&tool,&route].iter().any(|s|!s.is_empty()&&!mpt_catalog::safe_id(s)){
            return Err(Status::invalid_argument("invalid navigation id"))
        }
        self.activate(&q.surface,&tool,&route).map_err(|e|Status::failed_precondition(e.to_string()))?;
        empty()
    }
    async fn quit_runner(&self,r:Request<QuitRunnerRequest>)->Reply<()>{
        self.restart.store(r.get_ref().restart,Ordering::Release);
        self.shutdown.cancel();
        empty()
    }
}
fn normalize_invocation(q:&mut ExecuteCommandRequest){
    if q.invocation_id.is_empty(){q.invocation_id=uuid::Uuid::new_v4().to_string()}
}
impl Core{
    pub(crate) fn dispatch(&self,mut q:ExecuteCommandRequest)->Result<commands::Pending,Status>{
        normalize_invocation(&mut q);
        let command=q.command_id.clone();
        let args=q.args.as_ref().map(struct_to_json).unwrap_or_else(||json!({}));
        let catalog=self.catalog.read();
        let owner=mpt_tools::owner(&command);
        let module=match owner{
            Some(t) if catalog.enabled(t)=>t.module.clone(),
            Some(_)=>return Err(Status::failed_precondition("module disabled")),
            None if command.starts_with("ddns.")&&cfg!(windows)=>"ddns".to_string(),
            None if command.starts_with("desktop.")=>"desktop".to_string(),
            None if command=="broker.secret.self-test"=>"runner".to_string(),
            None if matches!(command.as_str(),"host.runner.autostart.status"|"host.runner.autostart.enable"|"host.runner.autostart.disable")=>"runner".to_string(),
            None=>return Err(Status::not_found("unknown command")),
        };
        let host=self.clone();
        self.commands.start(q,module,self.events.clone(),self.logs.clone(),self.shutdown.clone(),move |cancel|async move{
            if command.starts_with("desktop."){return host.desktop_command(&command,args).await}
            if command=="broker.secret.self-test"{return crate::secret_test::run(host.root.as_ref().clone(),args).await}
            if command.starts_with("host.runner.autostart."){return crate::autostart::run(&command,args).await}
            if let Some(t)=owner{
                if let Some(target)=t.commands.iter().find(|c|c["id"]==command&&command!="xbrd.open.panel"&&c["execution"]["type"]=="navigation"){
                    let route=target["execution"]["routeId"].as_str().unwrap_or(&t.primary);
                    host.activate("tool",&t.id,route)?;
                    return Ok(json!({"toolId":t.id,"routeId":route}));
                }
            }
            if let Some(t)=owner{host.watch_tool(&t.id);}
            let result=mpt_tools::execute_with_cancel(&host.root,&command,args,cancel).await;
            if owner.is_some_and(|t|t.id=="file-transfer"){
                crate::transfer_events::notify_available(&host.root);
            }
            result
        })
    }
    pub(crate) async fn refresh_panels(&self)->Result<(),Status>{
        let panels=self.disk(|s|Ok(Catalog::discover(&s.paths().root))).await?;
        self.catalog.write().replace_panels(panels);
        self.events.publish("runner","registry.loaded",json!({}));
        Ok(())
    }
}
