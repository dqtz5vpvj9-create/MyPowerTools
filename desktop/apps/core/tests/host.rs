//! Exercise both production gRPC servers over isolated native pipes with temporary data.
use std::{sync::Arc,time::Duration};
use mpt_core::{Core,Endpoints};
use mpt_protocol::{host::{*,host_control_client::HostControlClient},service::{self as sm,service_manager_client::ServiceManagerClient},AuthTokenStore,BearerTokenClientInterceptor as Auth,json_to_struct,struct_to_json};
use mpt_supervisor::Supervisor;
use serde_json::json;
use tokio::time::timeout;
use tonic::{Request,Code};
use uuid::Uuid;

fn endpoint()->String{
    let id=format!("mpt-test-{}",Uuid::new_v4().simple());
    #[cfg(unix)]
    return format!("/tmp/{id}.sock");
    #[cfg(windows)]
    id
}
fn addresses()->Endpoints{Endpoints{host:endpoint(),service:endpoint()}}
fn test_core(p:&std::path::Path)->Core{
    Core::with_supervisor(p.into(),|specs|Supervisor::new(specs,|_unit,stop|async move{
        stop.cancelled().await;Ok(())
    })).unwrap()
}
async fn channel(addr:&str)->tonic::transport::Channel{
    for _ in 0..100{
        if let Ok(client)=mpt_protocol::connect_with_timeout(addr,Duration::from_millis(100)).await{return client}
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("endpoint not ready")
}
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn shared_host_auth_reconnect_scope_shutdown(){
    timeout(Duration::from_secs(18),async{
        let temp=tempfile::tempdir().unwrap();
        let opened=Arc::new(parking_lot::Mutex::new(Vec::new()));
        let record=opened.clone();
        let core=test_core(temp.path()).with_launcher(move|s,t,r|{
            record.lock().push((s.to_owned(),t.to_owned(),r.to_owned()));Ok(())
        });
        let addr=addresses();
        let server=tokio::spawn({let c=core.clone();let a=addr.clone();async move{c.serve(a).await}});
        let hc=channel(&addr.host).await;
        let sc=channel(&addr.service).await;
        let mut unauth=HostControlClient::new(hc.clone());
        assert_eq!(unauth.ping(PingRequest::default()).await.unwrap_err().code(),Code::Unauthenticated);
        let key=AuthTokenStore::host_control().try_read_token(Some(temp.path())).unwrap();
        let skey=AuthTokenStore::service_manager().try_read_token(Some(temp.path())).unwrap();
        assert_ne!(key,skey);
        let mut host=HostControlClient::with_interceptor(hc.clone(),Auth::host_control(key.clone()));
        let mut services=ServiceManagerClient::with_interceptor(sc,Auth::service_manager(skey));
        assert_eq!(host.ping(PingRequest::default()).await.unwrap().get_ref().state,"running");
        let duplicate=test_core(temp.path());
        let result=duplicate.serve(addresses()).await;
        assert!(result.is_err());
        let tools=host.list_tools(ListToolsRequest::default()).await.unwrap().into_inner().tools;
        assert_eq!(tools.len(),mpt_catalog::desktop_tools().count());
        let target="remote-notifications.service";
        let operation=||sm::UnitOpRequest{unit_id:target.into(),..Default::default()};
        let active=services.start(operation()).await.unwrap().into_inner();
        assert_eq!(active.pid,0);
        assert_eq!(active.execution_mode,"embedded");
        assert_eq!(active.state(),sm::UnitState::Active);
        let mut spoof=Request::new(operation());
        spoof.metadata_mut().insert(mpt_protocol::CALLER_TOOL_HEADER,"another-tool".parse().unwrap());
        assert_eq!(services.stop(spoof).await.unwrap_err().code(),Code::PermissionDenied);
        let second=services.restart(operation()).await.unwrap().into_inner();
        assert!(second.generation>active.generation);
        let mut r=host.execute_command_stream(ExecuteCommandRequest{
            invocation_id:"replay-1".into(),command_id:"desktop.favorite".into(),
            args:Some(json_to_struct(&json!({"id":"remote-notifications","favorite":true})))
        }).await.unwrap().into_inner();
        assert_eq!(r.message().await.unwrap().unwrap().state,"running");
        let done=r.message().await.unwrap().unwrap();
        assert!(done.terminal);
        assert_eq!(done.final_response.unwrap().state,"succeeded");
        drop(r);drop(host);
        let mut host=HostControlClient::with_interceptor(channel(&addr.host).await,Auth::host_control(key));
        let prefs=host.execute_command(ExecuteCommandRequest{command_id:"desktop.preferences".into(),..Default::default()}).await.unwrap().into_inner();
        let prefs:serde_json::Value=serde_json::from_str(&prefs.summary).unwrap();
        assert_eq!(prefs["favorites"],json!(["remote-notifications"]));
        assert_eq!(services.get_unit(sm::GetUnitRequest{unit_id:target.into()}).await.unwrap().get_ref().generation,second.generation);
        let module="android-tools.notifications";
        host.set_module_enabled(SetModuleEnabledRequest{module_id:module.into(),enabled:false}).await.unwrap();
        assert_eq!(services.get_unit(sm::GetUnitRequest{unit_id:target.into()}).await.unwrap().get_ref().state(),sm::UnitState::Inactive);
        let req=ExecuteCommandRequest{command_id:"android-tools.notifications.sync-now".into(),..Default::default()};
        assert_eq!(host.execute_command(req).await.unwrap_err().code(),Code::FailedPrecondition);
        host.open_shell(OpenShellRequest{surface:"home".into(),..Default::default()}).await.unwrap();
        assert_eq!(opened.lock().len(),1);
        let diag=host.get_runtime_diagnostics(RuntimeDiagnosticsRequest{}).await.unwrap().into_inner();
        assert_eq!(diag.counts.unwrap().disabled_module_count,1);
        assert!(diag.dotnet_version.is_empty());
        host.quit_runner(QuitRunnerRequest::default()).await.unwrap();
        server.await.unwrap().unwrap();
        assert!(core.cancellation().is_cancelled());
    }).await.expect("shared service deadlock")
}

#[tokio::test]
async fn settings_revision_events_and_panel_rollback(){
    use mpt_protocol::host::host_control_server::HostControl;
    let dir=tempfile::tempdir().unwrap();
    let core=test_core(dir.path());
    let module_id="screenshot".to_string();
    let rev=core.get_settings(Request::new(GetSettingsRequest{module_id:module_id.clone()})).await.unwrap().into_inner().revision;
    let update=UpdateSettingsRequest{module_id:module_id.clone(),expected_revision:rev,patch:Some(json_to_struct(&json!({"scale":1.5})))};
    let saved=core.update_settings(Request::new(update.clone())).await.unwrap().into_inner();
    assert_eq!(struct_to_json(&saved.values.unwrap())["scale"],1.5);
    assert_eq!(core.update_settings(Request::new(update)).await.unwrap_err().code(),Code::Aborted);
    let file=dir.path().join("notes.mpt.json");
    std::fs::write(&file,r#"{"title":"Notes","url":"https://notes.example.test/"}"#).unwrap();
    let result=core.install_package(Request::new(InstallPackageRequest{source_directory:file.display().to_string()})).await.unwrap().into_inner();
    assert!(result.success,"{}",result.message);
    let req=||Request::new(PackageOperationRequest{package_id:"custom.notes".into()});
    assert!(core.uninstall_package(req()).await.unwrap().get_ref().success);
    assert!(!dir.path().join("custom-tools/notes.mpt.json").exists());
    assert!(core.rollback_package(req()).await.unwrap().get_ref().success);
    let web=core.get_tool(Request::new(GetToolRequest{tool_id:"custom.notes".into()})).await.unwrap().into_inner();
    assert_eq!(web.routes[0].surface_kind,"web");
    assert!(web.routes[0].assembly.is_empty());
    core.publish_tool_event(Request::new(PublishToolEventRequest{tool_id:module_id,topic:"notification.received".into(),payload_json:json!({"level":"info","title":"test","body":"received"}).to_string()})).await.unwrap();
    let notes=core.list_notifications(Request::new(ListNotificationsRequest::default())).await.unwrap().into_inner();
    assert_eq!(notes.unread_count,1);
    let id=notes.notifications[0].id.clone();
    let read=core.set_notification_read_state(Request::new(SetNotificationReadStateRequest{notification_id:id,is_read:true})).await.unwrap();
    assert!(read.get_ref().changed);
    assert_eq!(core.list_notifications(Request::new(ListNotificationsRequest::default())).await.unwrap().get_ref().unread_count,0);
}

#[tokio::test(flavor="multi_thread",worker_threads=3)]
async fn real_worker_survives_window_disconnect_and_profile_state_persists(){
    timeout(Duration::from_secs(30),async{
        let temp=tempfile::tempdir().unwrap();
        let root=temp.path();
        let addr=addresses();
        let core=Core::open(root.to_path_buf()).unwrap();
        let server=tokio::spawn({let c=core.clone();let a=addr.clone();async move{c.serve(a).await}});
        let channel1=channel(&addr.host).await;
        let key=AuthTokenStore::host_control().try_read_token(Some(root)).unwrap();
        let skey=AuthTokenStore::service_manager().try_read_token(Some(root)).unwrap();
        let mut host=HostControlClient::with_interceptor(channel1,Auth::host_control(key.clone()));
        let mut services=ServiceManagerClient::with_interceptor(channel(&addr.service).await,Auth::service_manager(skey.clone()));
        let units=services.list_units(sm::ListUnitsRequest::default()).await.unwrap().into_inner().units;
        assert!(!units.is_empty());
        assert!(units.iter().all(|u|!u.autostart),"fresh profiles must not start external activity");
        let op=||sm::UnitOpRequest{unit_id:"remote-tool-gateway.service".into(),..Default::default()};
        // listenerEnabled=false on a fresh profile. No network or OS vault access.
        let started=services.start(op()).await.unwrap().into_inner();
        assert!(started.generation>=1);
        let run=|id:&str,args:serde_json::Value|ExecuteCommandRequest{
            command_id:id.into(),invocation_id:Uuid::new_v4().to_string(),args:Some(json_to_struct(&args))
        };
        let query=host.execute_command(run("desktop.favorite",json!({"id":"file-transfer","favorite":true}))).await.unwrap().into_inner();
        assert_eq!(query.state,"succeeded","{}",query.error_message);
        let state:serde_json::Value=serde_json::from_str(&query.summary).unwrap();
        assert_eq!(state["corePid"],std::process::id());
        #[cfg(windows)] assert!(state["coreMiB"].as_f64().unwrap()>0.0);
        host.execute_command(run("desktop.opened",json!({"id":"file-transfer"}))).await.unwrap();
        host.execute_command(run("desktop.theme",json!({"theme":"dark"}))).await.unwrap();
        let tools=host.list_tools(ListToolsRequest{include_disabled:true}).await.unwrap().into_inner().tools;
        assert_eq!(tools.len(),mpt_catalog::desktop_tools().count());
        assert!(!tools.iter().flat_map(|t|&t.routes).any(|r|!r.assembly.is_empty()));
        drop(host);
        drop(services);

        let mut service=ServiceManagerClient::with_interceptor(channel(&addr.service).await,Auth::service_manager(skey));
        let active=service.get_unit(sm::GetUnitRequest{unit_id:op().unit_id}).await.unwrap().into_inner();
        assert_eq!(active.generation,started.generation);
        assert_eq!(active.state(),sm::UnitState::Active);
        assert_eq!(active.execution_mode,"embedded");
        let mut again=HostControlClient::with_interceptor(channel(&addr.host).await,Auth::host_control(key));
        let view=again.execute_command(run("desktop.preferences",json!({}))).await.unwrap().into_inner();
        let prefs:serde_json::Value=serde_json::from_str(&view.summary).unwrap();
        assert_eq!(prefs["recent"][0],"file-transfer");
        assert!(prefs["favorites"].as_array().unwrap().contains(&json!("file-transfer")));
        assert_eq!(prefs["theme"],"dark");
        again.set_module_enabled(SetModuleEnabledRequest{module_id:"remote-tool-gateway".into(),enabled:false}).await.unwrap();
        let stopped=service.get_unit(sm::GetUnitRequest{unit_id:op().unit_id}).await.unwrap().into_inner();
        assert_eq!(stopped.state(),sm::UnitState::Inactive);
        // Disabled units refuse activation via an Inactive snapshot with last_error (matching legacy UnitSupervisor/ServiceManagerGrpcService).
        let refused=service.start(op()).await.unwrap().into_inner();
        assert_eq!(refused.state(),sm::UnitState::Inactive);
        assert_eq!(refused.generation,stopped.generation);
        assert_eq!(refused.pid,0);
        assert!(refused.readiness.as_ref().is_some_and(|r|!r.ok));
        assert_eq!(refused.last_error,format!("unit '{}' is disabled",op().unit_id));
        assert!(refused.event_seq>stopped.event_seq);
        core.cancellation().cancel();
        drop(again);
        drop(service);
        server.await.unwrap().unwrap();
    }).await.expect("native embedded integration timed out");
}
