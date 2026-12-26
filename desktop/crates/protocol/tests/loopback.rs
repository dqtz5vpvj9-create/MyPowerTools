use mpt_protocol::auth::{
    BearerTokenClientInterceptor, BearerTokenServerInterceptor, CALLER_TOOL_HEADER,
    CallerToolInterceptor, SERVICE_MANAGER_AUTH_HEADER, caller_tool_id, generate_token,
    verify_bearer_token,
};
use mpt_protocol::host::host_control_client::HostControlClient;
use mpt_protocol::host::host_control_server::{HostControl, HostControlServer};
use mpt_protocol::host::{PingRequest, PingResponse};
use mpt_protocol::module::module_control_client::ModuleControlClient;
use mpt_protocol::module::module_control_server::{ModuleControl, ModuleControlServer};
use mpt_protocol::module::{InitializeRequest, InitializeResponse};
use mpt_protocol::service::service_manager_client::ServiceManagerClient;
use mpt_protocol::service::service_manager_server::{ServiceManager, ServiceManagerServer};
use mpt_protocol::service::{
    GetUnitRequest, ListUnitsRequest, ListUnitsResponse, ReloadRequest, ReloadResponse,
    ShutdownRequest, ShutdownResponse, SubscribeUnitEventsRequest, TailLogsRequest, UnitEvent,
    UnitOpRequest, UnitSnapshot, UnitState,
};
use mpt_protocol::{
    HOST_VERSION, MODULE_PROTOCOL_VERSION, connect, incoming, json_to_struct, struct_to_json,
};
use prost::Message;
use serde_json::json;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;
use tonic::service::Interceptor;
use tonic::transport::Server;
use tonic::{Code, Request, Response, Status};

fn test_endpoint(label: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("mpt-proto-test-{label}-{}-{nanos}", std::process::id());
    #[cfg(windows)]
    {
        name
    }
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("{name}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

type EmptyStream<T> = Pin<Box<dyn futures_core::Stream<Item = Result<T, Status>> + Send + 'static>>;

struct TestServiceManager {
    expected_token: String,
}

#[tonic::async_trait]
impl ServiceManager for TestServiceManager {
    type TailLogsStream = EmptyStream<mpt_protocol::service::LogEntry>;
    type SubscribeUnitEventsStream = EmptyStream<UnitEvent>;

    async fn list_units(
        &self,
        request: Request<ListUnitsRequest>,
    ) -> Result<Response<ListUnitsResponse>, Status> {
        verify_bearer_token(
            request.metadata(),
            SERVICE_MANAGER_AUTH_HEADER,
            &self.expected_token,
        )?;
        let caller = caller_tool_id(request.metadata()).unwrap_or_default();
        let unit = UnitSnapshot {
            unit_id: "unit.embedded".to_owned(),
            tool_id: caller.to_owned(),
            display_name: "Embedded Task".to_owned(),
            state: UnitState::Active as i32,
            pid: 0,
            execution_mode: "embedded".to_owned(),
            generation: 7,
            ..Default::default()
        };
        Ok(Response::new(ListUnitsResponse { units: vec![unit] }))
    }

    async fn get_unit(
        &self,
        request: Request<GetUnitRequest>,
    ) -> Result<Response<UnitSnapshot>, Status> {
        Ok(Response::new(UnitSnapshot {
            unit_id: request.into_inner().unit_id,
            pid: 0,
            execution_mode: "embedded".to_owned(),
            generation: 3,
            ..Default::default()
        }))
    }

    async fn start(
        &self,
        _request: Request<UnitOpRequest>,
    ) -> Result<Response<UnitSnapshot>, Status> {
        Err(Status::unimplemented("not used in loopback test"))
    }

    async fn stop(
        &self,
        _request: Request<UnitOpRequest>,
    ) -> Result<Response<UnitSnapshot>, Status> {
        Err(Status::unimplemented("not used in loopback test"))
    }

    async fn restart(
        &self,
        request: Request<UnitOpRequest>,
    ) -> Result<Response<UnitSnapshot>, Status> {
        Ok(Response::new(UnitSnapshot {
            unit_id: request.into_inner().unit_id,
            pid: 0,
            execution_mode: "embedded".to_owned(),
            generation: 4,
            ..Default::default()
        }))
    }

    async fn reload(
        &self,
        _request: Request<ReloadRequest>,
    ) -> Result<Response<ReloadResponse>, Status> {
        Ok(Response::new(ReloadResponse { unit_count: 1 }))
    }

    async fn tail_logs(
        &self,
        _request: Request<TailLogsRequest>,
    ) -> Result<Response<Self::TailLogsStream>, Status> {
        Err(Status::unimplemented("not used in loopback test"))
    }

    async fn subscribe_unit_events(
        &self,
        _request: Request<SubscribeUnitEventsRequest>,
    ) -> Result<Response<Self::SubscribeUnitEventsStream>, Status> {
        Err(Status::unimplemented("not used in loopback test"))
    }

    async fn shutdown(
        &self,
        _request: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        Ok(Response::new(ShutdownResponse { ok: true }))
    }
}

struct TestHostControl;

#[tonic::async_trait]
impl HostControl for TestHostControl {
    type ExecuteCommandStreamStream = EmptyStream<mpt_protocol::host::CommandExecutionEvent>;
    type TailLogsStream = EmptyStream<mpt_protocol::host::LogEntry>;
    type SubscribeHostEventsStream = EmptyStream<mpt_protocol::host::HostEvent>;

    async fn ping(&self, _request: Request<PingRequest>) -> Result<Response<PingResponse>, Status> {
        Ok(Response::new(PingResponse {
            runner_version: HOST_VERSION.to_owned(),
            state: "running".to_owned(),
        }))
    }

    async fn get_dashboard_snapshot(
        &self,
        _request: Request<mpt_protocol::host::DashboardSnapshotRequest>,
    ) -> Result<Response<mpt_protocol::host::DashboardSnapshot>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_tools(
        &self,
        _request: Request<mpt_protocol::host::ListToolsRequest>,
    ) -> Result<Response<mpt_protocol::host::ListToolsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn get_tool(
        &self,
        _request: Request<mpt_protocol::host::GetToolRequest>,
    ) -> Result<Response<mpt_protocol::host::ToolDescriptor>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn refresh_tools(
        &self,
        _request: Request<mpt_protocol::host::RefreshToolsRequest>,
    ) -> Result<Response<mpt_protocol::host::ListToolsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn publish_tool_event(
        &self,
        _request: Request<mpt_protocol::host::PublishToolEventRequest>,
    ) -> Result<Response<mpt_protocol::host::PublishToolEventResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_packages(
        &self,
        _request: Request<mpt_protocol::host::ListPackagesRequest>,
    ) -> Result<Response<mpt_protocol::host::ListPackagesResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn install_package(
        &self,
        _request: Request<mpt_protocol::host::InstallPackageRequest>,
    ) -> Result<Response<mpt_protocol::host::PackageOperationResult>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn repair_package(
        &self,
        _request: Request<mpt_protocol::host::PackageOperationRequest>,
    ) -> Result<Response<mpt_protocol::host::PackageOperationResult>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn uninstall_package(
        &self,
        _request: Request<mpt_protocol::host::PackageOperationRequest>,
    ) -> Result<Response<mpt_protocol::host::PackageOperationResult>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn rollback_package(
        &self,
        _request: Request<mpt_protocol::host::PackageOperationRequest>,
    ) -> Result<Response<mpt_protocol::host::PackageOperationResult>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_modules(
        &self,
        _request: Request<mpt_protocol::host::ListModulesRequest>,
    ) -> Result<Response<mpt_protocol::host::ListModulesResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn get_runtime_diagnostics(
        &self,
        _request: Request<mpt_protocol::host::RuntimeDiagnosticsRequest>,
    ) -> Result<Response<mpt_protocol::host::RuntimeDiagnostics>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn restart_runtime_process(
        &self,
        _request: Request<mpt_protocol::host::RestartRuntimeProcessRequest>,
    ) -> Result<Response<mpt_protocol::host::RuntimeProcessRestartResult>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn set_runtime_process_restart_policy(
        &self,
        _request: Request<mpt_protocol::host::SetRuntimeProcessRestartPolicyRequest>,
    ) -> Result<Response<mpt_protocol::host::RuntimeProcessPolicyResult>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn set_module_enabled(
        &self,
        _request: Request<mpt_protocol::host::SetModuleEnabledRequest>,
    ) -> Result<Response<mpt_protocol::host::ModuleDetail>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn get_module_detail(
        &self,
        _request: Request<mpt_protocol::host::GetModuleDetailRequest>,
    ) -> Result<Response<mpt_protocol::host::ModuleDetail>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_commands(
        &self,
        _request: Request<mpt_protocol::host::ListCommandsRequest>,
    ) -> Result<Response<mpt_protocol::host::ListCommandsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn execute_command(
        &self,
        _request: Request<mpt_protocol::host::ExecuteCommandRequest>,
    ) -> Result<Response<mpt_protocol::host::CommandExecutionResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn execute_command_stream(
        &self,
        _request: Request<mpt_protocol::host::ExecuteCommandRequest>,
    ) -> Result<Response<Self::ExecuteCommandStreamStream>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn cancel_command(
        &self,
        _request: Request<mpt_protocol::host::CancelCommandRequest>,
    ) -> Result<Response<mpt_protocol::host::CancelCommandResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_broker_audit(
        &self,
        _request: Request<mpt_protocol::host::ListBrokerAuditRequest>,
    ) -> Result<Response<mpt_protocol::host::ListBrokerAuditResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_notifications(
        &self,
        _request: Request<mpt_protocol::host::ListNotificationsRequest>,
    ) -> Result<Response<mpt_protocol::host::ListNotificationsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn set_notification_read_state(
        &self,
        _request: Request<mpt_protocol::host::SetNotificationReadStateRequest>,
    ) -> Result<Response<mpt_protocol::host::SetNotificationReadStateResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn get_settings_schema(
        &self,
        _request: Request<mpt_protocol::host::GetSettingsSchemaRequest>,
    ) -> Result<Response<mpt_protocol::host::SettingsSchema>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn get_settings(
        &self,
        _request: Request<mpt_protocol::host::GetSettingsRequest>,
    ) -> Result<Response<mpt_protocol::host::SettingsSnapshot>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn update_settings(
        &self,
        _request: Request<mpt_protocol::host::UpdateSettingsRequest>,
    ) -> Result<Response<mpt_protocol::host::SettingsSnapshot>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn tail_logs(
        &self,
        _request: Request<mpt_protocol::host::TailLogsRequest>,
    ) -> Result<Response<Self::TailLogsStream>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn subscribe_host_events(
        &self,
        _request: Request<mpt_protocol::host::HostEventsRequest>,
    ) -> Result<Response<Self::SubscribeHostEventsStream>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn open_shell(
        &self,
        _request: Request<mpt_protocol::host::OpenShellRequest>,
    ) -> Result<Response<()>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn quit_runner(
        &self,
        _request: Request<mpt_protocol::host::QuitRunnerRequest>,
    ) -> Result<Response<()>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

struct TestModuleControl;

#[tonic::async_trait]
impl ModuleControl for TestModuleControl {
    type ExecuteCommandStreamStream = EmptyStream<mpt_protocol::module::CommandExecutionEvent>;
    type TailLogsStream = EmptyStream<mpt_protocol::module::LogEntry>;
    type SubscribeEventsStream = EmptyStream<mpt_protocol::module::ModuleEvent>;

    async fn initialize(
        &self,
        _request: Request<InitializeRequest>,
    ) -> Result<Response<InitializeResponse>, Status> {
        Ok(Response::new(InitializeResponse {
            ok: true,
            protocol_version: MODULE_PROTOCOL_VERSION.to_owned(),
            capabilities: vec!["status".to_owned()],
            error: None,
        }))
    }

    async fn get_status(
        &self,
        _request: Request<mpt_protocol::module::GetStatusRequest>,
    ) -> Result<Response<mpt_protocol::module::ModuleStatus>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_commands(
        &self,
        _request: Request<mpt_protocol::module::ListCommandsRequest>,
    ) -> Result<Response<mpt_protocol::module::ListCommandsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn execute_command(
        &self,
        _request: Request<mpt_protocol::module::ExecuteCommandRequest>,
    ) -> Result<Response<mpt_protocol::module::CommandExecution>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn execute_command_stream(
        &self,
        _request: Request<mpt_protocol::module::ExecuteCommandRequest>,
    ) -> Result<Response<Self::ExecuteCommandStreamStream>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn cancel_command(
        &self,
        _request: Request<mpt_protocol::module::CancelCommandRequest>,
    ) -> Result<Response<mpt_protocol::module::CancelCommandResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn get_settings_schema(
        &self,
        _request: Request<mpt_protocol::module::GetSettingsSchemaRequest>,
    ) -> Result<Response<mpt_protocol::module::SettingsSchema>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn get_settings(
        &self,
        _request: Request<mpt_protocol::module::GetSettingsRequest>,
    ) -> Result<Response<mpt_protocol::module::SettingsSnapshot>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn validate_settings(
        &self,
        _request: Request<mpt_protocol::module::ValidateSettingsRequest>,
    ) -> Result<Response<mpt_protocol::module::ValidationResult>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn apply_settings(
        &self,
        _request: Request<mpt_protocol::module::ApplySettingsRequest>,
    ) -> Result<Response<mpt_protocol::module::SettingsSnapshot>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_surfaces(
        &self,
        _request: Request<mpt_protocol::module::ListSurfacesRequest>,
    ) -> Result<Response<mpt_protocol::module::ListSurfacesResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn tail_logs(
        &self,
        _request: Request<mpt_protocol::module::TailLogsRequest>,
    ) -> Result<Response<Self::TailLogsStream>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn subscribe_events(
        &self,
        _request: Request<mpt_protocol::module::SubscribeEventsRequest>,
    ) -> Result<Response<Self::SubscribeEventsStream>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn dispose(
        &self,
        _request: Request<mpt_protocol::module::DisposeRequest>,
    ) -> Result<Response<mpt_protocol::module::DisposeResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

#[tokio::test]
async fn loopback_service_manager_auth_and_embedded_snapshot() {
    let endpoint = test_endpoint("sm");
    let token = generate_token().unwrap();
    let incoming_stream = incoming(&endpoint).unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let server_token = token.clone();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(ServiceManagerServer::with_interceptor(
                TestServiceManager {
                    expected_token: server_token.clone(),
                },
                BearerTokenServerInterceptor::service_manager(server_token),
            ))
            .serve_with_incoming_shutdown(incoming_stream, async move {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    // Unauthenticated client must fail.
    let unauth_channel = connect(&endpoint).await.unwrap();
    let mut unauth_client = ServiceManagerClient::new(unauth_channel);
    let err = unauth_client
        .list_units(ListUnitsRequest::default())
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);

    // Authenticated + scoped client succeeds and preserves execution_mode + generation + caller tool.
    let auth_channel = connect(&endpoint).await.unwrap();
    let auth_interceptor = BearerTokenClientInterceptor::service_manager(&token);
    let scope_interceptor = CallerToolInterceptor::new("remote-notifications").unwrap();
    let mut auth_client = ServiceManagerClient::with_interceptor(auth_channel, move |req| {
        let req = auth_interceptor.clone().call(req)?;
        scope_interceptor.clone().call(req)
    });
    let resp = auth_client
        .list_units(ListUnitsRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.units.len(), 1);
    let unit = &resp.units[0];
    assert_eq!(unit.unit_id, "unit.embedded");
    assert_eq!(unit.tool_id, "remote-notifications");
    assert_eq!(unit.pid, 0);
    assert_eq!(unit.execution_mode, "embedded");
    assert_eq!(unit.generation, 7);

    // Also verify a second sequential connection works on the same listener (Windows pipe inheritance).
    let second_channel = connect(&endpoint).await.unwrap();
    let mut second_client = ServiceManagerClient::with_interceptor(
        second_channel,
        BearerTokenClientInterceptor::service_manager(&token),
    );
    let mut req = Request::new(ListUnitsRequest::default());
    req.metadata_mut()
        .insert(CALLER_TOOL_HEADER, "paste-image".parse().unwrap());
    let second = second_client.list_units(req).await.unwrap().into_inner();
    assert_eq!(second.units[0].tool_id, "paste-image");

    let _ = shutdown_tx.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn loopback_host_control_and_module_control() {
    let endpoint = test_endpoint("all");
    let token = generate_token().unwrap();
    let incoming_stream = incoming(&endpoint).unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let server_token = token.clone();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(HostControlServer::with_interceptor(
                TestHostControl,
                BearerTokenServerInterceptor::host_control(server_token),
            ))
            .add_service(ModuleControlServer::new(TestModuleControl))
            .serve_with_incoming_shutdown(incoming_stream, async move {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    let channel = connect(&endpoint).await.unwrap();
    let mut host_client = HostControlClient::with_interceptor(
        channel.clone(),
        BearerTokenClientInterceptor::host_control(&token),
    );
    let ping = host_client
        .ping(PingRequest {
            client_id: "test".to_owned(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ping.runner_version, HOST_VERSION);
    assert_eq!(ping.state, "running");

    let mut module_client = ModuleControlClient::new(channel);
    let init = module_client
        .initialize(InitializeRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert!(init.ok);
    assert_eq!(init.protocol_version, MODULE_PROTOCOL_VERSION);

    let _ = shutdown_tx.send(());
    server.await.unwrap();
}

#[test]
fn unit_snapshot_wire_roundtrip_and_json_helpers() {
    let snapshot = UnitSnapshot {
        unit_id: "svc.demo".to_owned(),
        tool_id: "demo".to_owned(),
        display_name: "Demo".to_owned(),
        state: UnitState::Active as i32,
        pid: 0,
        execution_mode: "embedded".to_owned(),
        generation: 42,
        ..Default::default()
    };
    let encoded = snapshot.encode_to_vec();
    let decoded = UnitSnapshot::decode(encoded.as_slice()).unwrap();
    assert_eq!(decoded.pid, 0);
    assert_eq!(decoded.execution_mode, "embedded");
    assert_eq!(decoded.generation, 42);

    let payload = json!({
        "executionMode": "embedded",
        "generation": 42,
        "enabled": true,
        "threshold": 0.75,
        "tags": ["a", "b"],
        "nested": { "k": null }
    });
    assert_eq!(struct_to_json(&json_to_struct(&payload)), payload);
}
