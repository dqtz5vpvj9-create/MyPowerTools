//! Authenticated, wake-driven UI connection. Tasks live in mpt-core, so closing
//! the window drops the streams and never cancels outstanding work.
use anyhow::{Context,Result,ensure};
use mpt_protocol::{AuthTokenStore, BearerTokenClientInterceptor as Auth, host::{self as h,host_control_client::HostControlClient}, service::{self as s,service_manager_client::ServiceManagerClient},json_to_struct,struct_to_json};
use serde_json::{Value,json};
use std::{path::{Path,PathBuf},time::Duration,collections::HashMap};
use tokio::{sync::mpsc,task::JoinSet};
use tonic::{transport::Channel, service::interceptor::InterceptedService};
use crate::{Bus,Action,Message};
type Authenticated=InterceptedService<Channel,Auth>;
type Host=HostControlClient<Authenticated>;
type Service=ServiceManagerClient<Authenticated>;

#[derive(Clone)]
pub(super) struct Client { host:Host,service:Service }

fn date(time:Option<prost_types::Timestamp>)->String{
    time.and_then(|t|chrono::DateTime::from_timestamp(t.seconds,t.nanos as u32))
        .map(|dt|dt.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

impl Client {
    async fn open(root:&Path)->Result<Self>{
        let addr=std::env::var("MPT_HOSTCONTROL_ENDPOINT").or_else(|_|std::env::var("MPT_ENDPOINT_ADDRESS")).unwrap_or_else(|_|mpt_protocol::default_host_control_endpoint());
        let svc=std::env::var(mpt_protocol::SERVICE_MANAGER_ENDPOINT_ENV).unwrap_or_else(|_|mpt_protocol::default_service_manager_endpoint());
        Self::open_at(root,&addr,&svc).await
    }

    pub(super) async fn open_at(root:&Path,addr:&str,svc:&str)->Result<Self>{
        let host_token=AuthTokenStore::host_control().try_read_token(Some(root)).context("正在准备本机连接")?;
        let svc_token=AuthTokenStore::service_manager().try_read_token(Some(root)).context("服务尚未就绪")?;
        let timeout=Duration::from_millis(800);
        let (a,b)=tokio::try_join!(mpt_protocol::connect_with_timeout(addr,timeout),mpt_protocol::connect_with_timeout(svc,timeout))?;
        let mut host=HostControlClient::with_interceptor(a,Auth::host_control(host_token));
        let service=ServiceManagerClient::with_interceptor(b,Auth::service_manager(svc_token));
        let ping=tokio::time::timeout(timeout,host.ping(h::PingRequest::default())).await??.into_inner();
        ensure!(ping.state=="running","本机核心尚未就绪");
        Ok(Self{host,service})
    }

    async fn execute_raw(&self,command:&str,args:&Value)->Result<h::CommandExecutionResponse>{
        Ok(self.host.clone().execute_command(h::ExecuteCommandRequest{
            command_id:command.into(),invocation_id:uuid::Uuid::new_v4().to_string(),args:Some(json_to_struct(args))
        }).await?.into_inner())
    }

    async fn execute(&self,command:&str,args:&Value)->Result<Value>{
        let reply=self.execute_raw(command,args).await?;
        ensure!(reply.state=="succeeded","{}",
          if reply.error_message.is_empty(){reply.summary.as_str()}else{&reply.error_message});
        Ok(serde_json::from_str(&reply.summary).unwrap_or_else(|_|json!({"summary":reply.summary})))
    }

    pub(super) async fn snapshot(&self, full:bool)->Result<(u64,Value)>{
        let mut host=self.host.clone();
        // Capture the sequence first. Events published while loading are replayed.
        let dash=host.get_dashboard_snapshot(h::DashboardSnapshotRequest{locale:"zh-CN".into()}).await?.into_inner();
        let mut svc=self.service.clone();
        let mut hh=self.host.clone();
        let (diagnostics,units,notes)=tokio::try_join!(
            host.get_runtime_diagnostics(h::RuntimeDiagnosticsRequest{}),
            svc.list_units(s::ListUnitsRequest::default()),
            hh.list_notifications(h::ListNotificationsRequest{limit:200,..Default::default()})
        )?;
        let d=diagnostics.into_inner();
        let mut processes=vec![];
        let mib=|bytes:u64|bytes as f64/1048576.0;
        let core_mib=d.core_resources.as_ref().and_then(|s|{
            let value=s.private_bytes.or(s.physical_footprint_bytes).or(s.resident_bytes).map(mib);
            processes.push(json!({"name":"mpt-core","pid":s.pid,"memoryMiB":value}));
            value
        });
        let shell=mpt_protocol::resource_sample::sample_current_process();
        processes.push(json!({"name":"MyPowerTools","pid":shell.pid,
            "memoryMiB":shell.private_bytes.or(shell.physical_footprint_bytes).or(shell.resident_bytes).map(mib)}));
        let n=notes.into_inner();
        let services:Vec<_>=units.into_inner().units.into_iter().map(|unit|{
            let name=unit.state().as_str_name().trim_start_matches("UNIT_STATE_").to_ascii_lowercase();
            json!({"id":unit.unit_id,"title":unit.display_name,"state":name,"pid":unit.pid,
                "restartCount":unit.restart_count,"lastError":unit.last_error,"toolId":unit.tool_id,
                "autostart":unit.autostart,"executionMode":unit.execution_mode,"generation":unit.generation,
                "uptime":unit.uptime.map(|u|u.seconds).unwrap_or_default(),"version":unit.version})
        }).collect();
        let notifications:Vec<_>=n.notifications.into_iter().map(|entry|json!({
            "id":entry.id,"title":entry.title,"module":entry.module_id,"body":entry.body,
            "read":entry.is_read,"time":date(entry.time),"level":entry.level
        })).collect();
        let mut alerts:Vec<_>=dash.alerts.into_iter().map(|a|json!({
            "title":a.title,"body":a.body,"tool":"services","level":a.level
        })).collect();
        alerts.extend(notifications.iter().filter(|n|n["read"]==false).take(6).map(|n|json!({
            "title":n["title"],"body":n["body"],"tool":"notifications","level":n["level"]
        })));
        let modules:Vec<_>=d.modules.iter().map(|m|json!({"id":m.module_id,"title":m.display_name,
           "enabled":m.enabled,"state":m.state,"summary":m.summary})).collect();
        let commands:HashMap<_,_>=mpt_catalog::desktop_tools().flat_map(|t|t.commands.iter().map(move|c|(c["id"].as_str().unwrap_or_default(),(t,c)))).collect();
        let activity:Vec<_>=d.recent_commands.into_iter().filter(|e|!e.command_id.starts_with("desktop.")).map(|e|{
            let info=commands.get(e.command_id.as_str());
            let tool=info.map(|(t,_)|t.id.as_str()).unwrap_or(&e.module_id);
            let title=info.and_then(|(_,c)|c["title"].as_str()).unwrap_or(&e.command_id);
            json!({"id":e.invocation_id,"title":title,"time":date(e.started_at),"module":e.module_id,
                "command":e.command_id,"state":e.state,"tool":tool,"message":e.summary,
                "level":if e.state=="failed"{"error"}else{"info"}})
        }).collect();
        let tasks:Vec<_>=activity.iter().filter(|v|v["state"]=="running").collect();
        let uptime=d.collected_at.zip(d.started_at).map(|(end,start)|(end.seconds-start.seconds).max(0)).unwrap_or_default();
        let mut state=json!({
          "connected":true,"modules":modules,"services":services,"unread":n.unread_count,
          "notifications":notifications,"activity":activity,"tasks":tasks,"alerts":alerts,
          "processes":processes,"corePid":d.core_resources.as_ref().map(|s|s.pid),"coreMiB":core_mib,
          "notificationsDropped":n.history_buffer.map(|s|s.evicted_count).unwrap_or(0),
          "diagnostics":{"coreMiB":core_mib,"version":d.runner_version,"os":d.os_description,"modules":modules,
           "connected":true,"uptime":uptime,"architecture":d.process_architecture}
        });
        if full{
            let mut hh=self.host.clone();let mut h2=self.host.clone();let mut h3=self.host.clone();
            let (tools,packages,audit,commands)=tokio::try_join!(
               host.list_tools(h::ListToolsRequest{include_disabled:true}),
               hh.list_packages(h::ListPackagesRequest{include_disabled:true}),
               h2.list_broker_audit(h::ListBrokerAuditRequest{limit:100,..Default::default()}),
               h3.list_commands(h::ListCommandsRequest{include_dynamic:true,..Default::default()})
            )?;
            state["tools"]=Value::Array(tools.into_inner().tools.into_iter().map(|t|{
                let routes:Vec<_>=t.routes.into_iter().map(|r|json!({"id":r.route_id,"title":r.title,"kind":r.surface_kind,"external":r.open_external,"source":r.source})).collect();
                json!({"id":t.tool_id,"title":t.title,"module":t.owner_module_id,"description":t.description,
                  "primary":t.primary_route_id,"icon":t.icon,"category":t.category,"state":t.state,
                  "enabled":t.state!="disabled","routes":routes})
            }).collect());
            state["packages"]=Value::Array(packages.into_inner().packages.into_iter().map(|p|json!({
                "id":p.package_id,"title":p.display_name,"version":p.version,"state":p.trust_state,
                "publisher":p.publisher,"hashes":p.hashes,"signaturePath":p.signature_path
            })).collect());
            state["audit"]=Value::Array(audit.into_inner().entries.into_iter().map(|a|json!({"id":a.audit_id,
                "module":a.module_id,"time":date(a.time),"action":a.action_id,"reason":a.reason,"result":a.result})).collect());
            state["brokerAudit"]=state["audit"].clone();
            state["commands"]=Value::Array(commands.into_inner().commands.into_iter().map(|c|{
                let params:Vec<_>=c.parameters.into_iter().map(|p|json!({"id":p.id,"label":p.label,"type":p.r#type,
                 "required":p.required,"defaultValue":p.default_value})).collect();
                json!({"id":c.command_id,"module":c.module_id,"title":c.title,"subtitle":c.subtitle,
                   "kind":c.kind,"category":c.category,"danger":c.danger_level,"execution":c.execution.as_ref().map(struct_to_json),
                   "parameters":params,"requiresElevation":c.requires_elevation,"supportsCancellation":c.supports_cancellation})
            }).collect());
            let prefs=self.execute("desktop.preferences",&json!({})).await?;
            crate::merge(&mut state,prefs);
        }
        Ok((dash.event_seq,state))
    }
}

impl Client {
    async fn handle(&mut self,mut a:Action)->Result<Value>{
        let args=&a.args;
        let id=args["id"].as_str().unwrap_or_default().to_string();
        let enabled=||args["enabled"].as_bool().context("未指定目标状态");
        let mut host=self.host.clone();
        match a.command.as_str(){
            "module.enable"=>{
                host.set_module_enabled(h::SetModuleEnabledRequest{module_id:id,enabled:enabled()?}).await?;
            }
            "module.restart"=>{
                let units=self.service.list_units(s::ListUnitsRequest::default()).await?.into_inner().units;
                let tool=mpt_catalog::find(&id).map(|t|t.id.as_str()).unwrap_or(&id);
                let mut restarted=0;
                for u in units.into_iter().filter(|u|u.tool_id==tool&&u.state!=1){
                    self.service.restart(s::UnitOpRequest{unit_id:u.unit_id,..Default::default()}).await?;
                    restarted+=1;
                }
                ensure!(restarted!=0,"该工具没有运行中的服务");
            }
            "service.start"|"service.stop"|"service.restart"=>{
                let req=s::UnitOpRequest{unit_id:id,..Default::default()};
                match a.command.as_str(){
                    "service.start"=>self.service.start(req).await?,
                    "service.stop"=>self.service.stop(req).await?,
                    _=>self.service.restart(req).await?,
                };
            }
            "cancel"=>{
                let remote=host.cancel_command(h::CancelCommandRequest{invocation_id:id}).await?.into_inner();
                ensure!(remote.accepted,"任务已结束或无法取消");
            }
            "notifications.mark"=>{
                host.set_notification_read_state(h::SetNotificationReadStateRequest{
                    notification_id:id,is_read:args["read"].as_bool().unwrap_or(true)}).await?;
            }
            "notifications.clear"|"notifications.read-all"=>{
                return self.execute(&format!("desktop.{}",a.command),args).await;
            }
            "settings.load"|"settings.save"=>{
                let config=if a.command=="settings.save" {
                    ensure!(args["patch"].is_object(),"设置值应为 JSON 对象");
                    host.update_settings(h::UpdateSettingsRequest{module_id:id.clone(),
                      expected_revision:args["revision"].as_u64().context("设置版本无效")?,
                      patch:Some(json_to_struct(&args["patch"]))}).await?.into_inner()
                }else{
                    host.get_settings(h::GetSettingsRequest{module_id:id.clone()}).await?.into_inner()
                };
                let schema=host.get_settings_schema(h::GetSettingsSchemaRequest{module_id:id.clone()}).await?.into_inner();
                let parsed:Value=serde_json::from_str(&schema.schema_json).unwrap_or(json!({}));
                return Ok(json!({"id":id,"schema":parsed,"revision":config.revision,
                 "values":config.values.as_ref().map(struct_to_json).unwrap_or(json!({})),
                 "applyState":config.apply_state,"message":config.apply_message}))
            }
            "package.repair"|"package.remove"|"package.rollback"=>{
                let req=h::PackageOperationRequest{package_id:id};
                let response=match a.command.as_str(){
                    "package.repair"=>host.repair_package(req).await?,
                    "package.remove"=>host.uninstall_package(req).await?,
                    _=>host.rollback_package(req).await?,
                }.into_inner();
                ensure!(response.success,"{}",response.message);
                return Ok(json!({"message":response.message}))
            }
            "logs.export"=>{
                let requested=PathBuf::from(args["path"].as_str().context("请选择保存路径")?);
                let path=if requested.is_absolute(){requested}else{
                    ensure!(requested.components().count()==1,"请使用文件名或完整路径");
                    dirs::download_dir().context("未找到下载目录")?.join(requested)
                };
                let text=args["text"].as_str().context("未选择日志")?.to_owned();
                ensure!(path.is_absolute()&&path.extension().and_then(|v|v.to_str()).is_some_and(|s|matches!(s,"txt"|"jsonl"|"log"|"json"|"csv")),"请使用完整的日志文件路径");
                tokio::task::spawn_blocking(move||->Result<()>{
                    use std::io::Write;
                    let mut file=std::fs::OpenOptions::new().create_new(true).write(true).open(path).context("无法写入文件，请检查目录和重名文件")?;
                    file.write_all(text.as_bytes())?;
                    file.sync_data()?;
                    Ok(())
                }).await??;
            }
            "favorite"|"opened"|"theme"|"ui-scale"|"shortcuts.apply"=>return self.execute(&format!("desktop.{}",a.command),args).await,
            "xbrd.open.panel"=>{
                let data=self.execute("xbrd.open.panel",args).await?;
                return crate::external::run("xbrd","web.open",&data).await;
            }
            "web.open"|"ota.check"|"ota.apply"=>return crate::external::run(&a.route,&a.command,args).await,
            "remote-tool-gateway.confirmation.claim"=>{
                let claimed=self.execute("remote-tool-gateway.confirmation.claim",args).await?;
                let invocation_id=claimed["invocationId"].as_str().unwrap_or_default();
                let command_id=claimed["commandId"].as_str().unwrap_or_default();
                if invocation_id.is_empty()||command_id.is_empty(){
                    return Ok(claimed);
                }
                let exec_args=if claimed["args"].is_object(){
                    claimed["args"].clone()
                }else{
                    json!({})
                };
                let resolution=match self.execute_raw(command_id,&exec_args).await{
                    Ok(reply)=>{
                        let state=match reply.state.as_str(){
                            "succeeded"=>"succeeded",
                            "cancelled"|"canceled"=>"cancelled",
                            "permission-required"=>"permission-required",
                            _=>"failed",
                        };
                        let retryable=reply.retryable
                            ||state=="permission-required"
                            ||reply.error_code.eq_ignore_ascii_case("timeout");
                        json!({
                            "invocationId":invocation_id,
                            "accepted":true,
                            "state":state,
                            "summary":reply.summary,
                            "errorCode":reply.error_code,
                            "errorMessage":reply.error_message,
                            "retryable":retryable,
                        })
                    }
                    Err(err)=>json!({
                        "invocationId":invocation_id,
                        "accepted":true,
                        "state":"failed",
                        "summary":"",
                        "errorCode":"execution-failed",
                        "errorMessage":format!("{err:#}"),
                        "retryable":false,
                    }),
                };
                return self.execute("remote-tool-gateway.confirmation.resolve",&resolution).await;
            }
            "file-transfer.cloud.accounts.authorize.begin"=>{
                let mut login=args.clone();
                login["nativeAuthorizationAvailable"]=json!(crate::external::sibling("mpt-web").is_ok());
                let response=self.execute(&a.command,&login).await?;
                if let Some(payload)=crate::external::login(args,&response).await?{
                    return self.execute(&a.command.replace(".begin",".complete"),&payload).await
                }
                a.command=a.command.replace(".begin",".cancel");
                return self.execute(&a.command,&response).await;
            }
            _=>return self.execute(&a.command,args).await
        }
        Ok(json!({"ok":true}))
    }
}

fn spawn_core(root:&Path)->Result<()>{
    let mut cmd=crate::external::sibling("mpt-core")?;
    cmd.env("MPT_DATA_ROOT",root);
    if std::env::var_os("MPT_DEV_HEADLESS_CORE").is_some(){cmd.arg("--headless");}
    let mut child=cmd.spawn().context("无法启动 MyPowerTools 核心")?;
    std::thread::Builder::new().name("core-exit".into()).spawn(move||{let _=child.wait();})?;
    Ok(())
}

async fn stream(client:Client,requests:&mut mpsc::Receiver<Action>,bus:&Bus)->Result<()> {
    let mut host=client.host.clone();
    let (seq,snapshot)=client.snapshot(true).await?;
    #[cfg(windows)]
    let snapshot={
        let mut state=snapshot;
        // Off of the CPUI render thread, once per connection. A missing or
        // inconsistent receipt never turns on unattended updates.
        let enrolled=tokio::task::spawn_blocking(mpt_maintenance::is_enrolled).await.unwrap_or(false);
        state["maintenanceEnrolled"]=json!(enrolled);
        state
    };
    bus.send(Message::Snapshot(snapshot));
    let mut events=host.subscribe_host_events(h::HostEventsRequest{last_event_seq:seq}).await?.into_inner();
    let mut logs=host.tail_logs(h::TailLogsRequest::default()).await?.into_inner();
    let mut work:JoinSet<(Action,Result<Value>)>=JoinSet::new();
    let mut refresh=false;
    let mut strong=false;
    let mut deadline=tokio::time::Instant::now();
    loop{
        let mut full=false;
        tokio::select!{
            Some(result)=work.join_next(),if !work.is_empty()=>{
                let (action,reply)=result?;
                full=matches!(action.command.as_str(),"refresh"|"module.enable"|"package.repair"|"package.remove"|"package.rollback");
                bus.send(Message::Reply(action,reply));
            }
            request=requests.recv()=>{
                let Some(a)=request else{return Ok(())};
                if a.command=="refresh"{full=true;}
                else if work.len()>=24{
                    bus.send(Message::Reply(a,Err(anyhow::anyhow!("任务较多，请稍后重试"))));
                    continue;
                }else{
                    let mut c=client.clone();
                    work.spawn(async move{
                        let result=c.handle(a.clone()).await;
                        (a,result)
                    });
                    continue
                }
            }
            entry=logs.message()=>{
                let e=entry?.context("日志连接已断开")?;
                if !e.message.starts_with("desktop.preferences "){
                    bus.send(Message::Log(json!({"id":e.cursor,"title":e.module_id,"module":e.module_id,
                        "level":e.level,"time":date(e.time),"message":e.message})));
                }
                continue
            }
            item=events.message()=>{
                let e=item?.context("后台连接已断开")?;
                let data=e.payload.as_ref().map(struct_to_json).unwrap_or_default();
                match e.r#type.as_str(){
                    "desktop.close"=>{bus.send(Message::Close);continue}
                    "desktop.activate"=>{bus.send(Message::Activate(crate::Route::from_event(&data)));continue}
                    "desktop.shortcut"=>{bus.send(Message::Shortcut(data));continue}
                    "command.started"|"command.completed" if data["commandId"].as_str().is_some_and(|v|v.starts_with("desktop."))=>continue,
                    "registry.loaded"|"module.enabled"|"module.disabled"|"desktop.preferences.changed"|"replay.gap"=>full=true,
                    "command.started"|"command.completed"|"service.changed"=>{},
                _=>{
                    let passive=e.r#type.starts_with("desktop.rest.")||e.r#type.starts_with("transfer.");
                    bus.send(Message::Event(e.seq,e.source_id,e.r#type,data));
                    if passive{continue;}
                }
                }
            }
            _=async{tokio::time::sleep_until(deadline).await},if refresh=>{
                refresh=false;
                let (_,data)=client.snapshot(strong).await?;
                strong=false;
                bus.send(Message::Snapshot(data));
                continue
            }
        }
        // A burst of service and command events schedules one refresh. No idle timer.
        if !refresh{deadline=tokio::time::Instant::now()+Duration::from_millis(55);}
        refresh=true;
        strong|=full;
    }
}

/// Connect before trying to start the sibling so an installed service retains
/// ownership. User requests are never replayed after an uncertain disconnect.
pub async fn drive(root:PathBuf,mut requests:mpsc::Receiver<Action>,bus:Bus){
    let mut started=false;
    let mut attempts=0u32;
    loop {
        let error=match Client::open(&root).await{
            Ok(client)=>{
                attempts=0;
                started=true;
                match stream(client,&mut requests,&bus).await{
                    Ok(())=>return,
                    Err(e)=>e,
                }
            }
            Err(e) if !started=>{
                started=true;
                spawn_core(&root).err().unwrap_or(e)
            }
            Err(e)=>e
        };
        attempts+=1;
        if attempts>4||attempts==1{
            bus.send(Message::Offline(if attempts>4{format!("{error:#}")}else{String::new()}));
        }
        let delay=Duration::from_millis((40u64<<attempts.min(7)).min(5000));
        tokio::select! {
            _=tokio::time::sleep(delay)=>{}
            a=requests.recv()=>{
                let Some(a)=a else{return};
                if a.command=="refresh"{started=false;attempts=0;}
                else{bus.send(Message::Reply(a,Err(anyhow::anyhow!("核心离线，操作尚未执行"))));}
            }
        }
    }
}
