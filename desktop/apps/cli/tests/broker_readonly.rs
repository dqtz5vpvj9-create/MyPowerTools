use mpt_cli::broker::{PORTPROXY_LIST_COMMAND, build_portproxy_list_request, run_broker};
use mpt_core::Core;
use mpt_protocol::host::host_control_server::HostControl;
use mpt_protocol::host::{ExecuteCommandRequest, ListCommandsRequest, SetModuleEnabledRequest};
use serde_json::json;
use tonic::{Code, Request};

#[tokio::test]
async fn broker_listing_uses_registered_command() {
    let (command_id, args) = build_portproxy_list_request();
    assert_eq!(command_id, PORTPROXY_LIST_COMMAND);
    assert_eq!(command_id, "adb-forwarder.portproxy.list");
    assert_ne!(command_id, "broker.portproxy.list");
    assert_eq!(args, json!({}));

    let temp = tempfile::tempdir().unwrap();
    let core = Core::open(temp.path().to_path_buf()).unwrap();

    let commands = core
        .list_commands(Request::new(ListCommandsRequest::default()))
        .await
        .unwrap()
        .into_inner()
        .commands;
    assert!(
        commands.iter().any(|cmd| cmd.command_id == command_id),
        "expected '{command_id}' to be registered in mpt-core"
    );
    assert!(
        !commands
            .iter()
            .any(|cmd| cmd.command_id == "broker.portproxy.list"),
        "unregistered 'broker.portproxy.list' must not be assumed"
    );

    let unreg_err = core
        .execute_command(Request::new(ExecuteCommandRequest {
            invocation_id: "unreg-portproxy-list".to_owned(),
            command_id: "broker.portproxy.list".to_owned(),
            args: None,
        }))
        .await
        .unwrap_err();
    assert_eq!(unreg_err.code(), Code::NotFound);

    // Disable adb-forwarder so Core rejects the registered read-only command before running netsh.
    core.set_module_enabled(Request::new(SetModuleEnabledRequest {
        module_id: "adb-forwarder".to_owned(),
        enabled: false,
    }))
    .await
    .unwrap();
    let disabled_err = core
        .execute_command(Request::new(ExecuteCommandRequest {
            invocation_id: "disabled-portproxy-list".to_owned(),
            command_id: command_id.to_owned(),
            args: None,
        }))
        .await
        .unwrap_err();
    assert_eq!(disabled_err.code(), Code::FailedPrecondition);
    assert_eq!(disabled_err.message(), "module disabled");
}

#[tokio::test]
async fn broker_portproxy_rejects_write_subcommands_without_connecting() {
    for sub in ["apply", "remove"] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_broker(&["portproxy".to_owned(), sub.to_owned()], &mut out, &mut err).await;
        assert_eq!(code, 2);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("ElevatedBroker approval workflow")
        );
        assert!(err.is_empty());
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn broker_portproxy_list_reports_windows_only_off_windows() {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_broker(&["portproxy".to_owned(), "list".to_owned()], &mut out, &mut err).await;
    assert_eq!(code, 1);
    assert!(out.is_empty());
    assert!(
        String::from_utf8(err)
            .unwrap()
            .contains("supported only on Windows")
    );
}

#[cfg(windows)]
mod windows_mock_ipc {
    use super::*;
    use mpt_protocol::host::host_control_server::HostControlServer;
    use mpt_protocol::host::*;
    use mpt_protocol::{AuthTokenStore, BearerTokenServerInterceptor, incoming, struct_to_json};
    use serde_json::Value;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::sync::oneshot;
    use tonic::transport::Server;
    use tonic::{Response, Status};

    type Reply<T> = Result<Response<T>, Status>;

    struct MockHostControl {
        recorded: Arc<Mutex<Vec<(String, Value)>>>,
        responses: Arc<Mutex<VecDeque<Result<CommandExecutionResponse, Status>>>>,
    }

    #[tonic::async_trait]
    impl HostControl for MockHostControl {
        type ExecuteCommandStreamStream = <Core as HostControl>::ExecuteCommandStreamStream;
        type TailLogsStream = <Core as HostControl>::TailLogsStream;
        type SubscribeHostEventsStream = <Core as HostControl>::SubscribeHostEventsStream;

        async fn ping(&self, _: Request<PingRequest>) -> Reply<PingResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn get_dashboard_snapshot(
            &self,
            _: Request<DashboardSnapshotRequest>,
        ) -> Reply<DashboardSnapshot> {
            Err(Status::unimplemented("not used"))
        }
        async fn list_tools(&self, _: Request<ListToolsRequest>) -> Reply<ListToolsResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn get_tool(&self, _: Request<GetToolRequest>) -> Reply<ToolDescriptor> {
            Err(Status::unimplemented("not used"))
        }
        async fn refresh_tools(
            &self,
            _: Request<RefreshToolsRequest>,
        ) -> Reply<ListToolsResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn publish_tool_event(
            &self,
            _: Request<PublishToolEventRequest>,
        ) -> Reply<PublishToolEventResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn list_packages(
            &self,
            _: Request<ListPackagesRequest>,
        ) -> Reply<ListPackagesResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn install_package(
            &self,
            _: Request<InstallPackageRequest>,
        ) -> Reply<PackageOperationResult> {
            Err(Status::unimplemented("not used"))
        }
        async fn repair_package(
            &self,
            _: Request<PackageOperationRequest>,
        ) -> Reply<PackageOperationResult> {
            Err(Status::unimplemented("not used"))
        }
        async fn uninstall_package(
            &self,
            _: Request<PackageOperationRequest>,
        ) -> Reply<PackageOperationResult> {
            Err(Status::unimplemented("not used"))
        }
        async fn rollback_package(
            &self,
            _: Request<PackageOperationRequest>,
        ) -> Reply<PackageOperationResult> {
            Err(Status::unimplemented("not used"))
        }
        async fn list_modules(
            &self,
            _: Request<ListModulesRequest>,
        ) -> Reply<ListModulesResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn get_runtime_diagnostics(
            &self,
            _: Request<RuntimeDiagnosticsRequest>,
        ) -> Reply<RuntimeDiagnostics> {
            Err(Status::unimplemented("not used"))
        }
        async fn restart_runtime_process(
            &self,
            _: Request<RestartRuntimeProcessRequest>,
        ) -> Reply<RuntimeProcessRestartResult> {
            Err(Status::unimplemented("not used"))
        }
        async fn set_runtime_process_restart_policy(
            &self,
            _: Request<SetRuntimeProcessRestartPolicyRequest>,
        ) -> Reply<RuntimeProcessPolicyResult> {
            Err(Status::unimplemented("not used"))
        }
        async fn set_module_enabled(
            &self,
            _: Request<SetModuleEnabledRequest>,
        ) -> Reply<ModuleDetail> {
            Err(Status::unimplemented("not used"))
        }
        async fn get_module_detail(
            &self,
            _: Request<GetModuleDetailRequest>,
        ) -> Reply<ModuleDetail> {
            Err(Status::unimplemented("not used"))
        }
        async fn list_commands(
            &self,
            _: Request<ListCommandsRequest>,
        ) -> Reply<ListCommandsResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn execute_command(
            &self,
            request: Request<ExecuteCommandRequest>,
        ) -> Reply<CommandExecutionResponse> {
            let req = request.into_inner();
            let args = req
                .args
                .as_ref()
                .map(struct_to_json)
                .unwrap_or_else(|| json!({}));
            self.recorded.lock().unwrap().push((req.command_id, args));
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(Status::internal("no mock response queued")));
            next.map(Response::new)
        }
        async fn execute_command_stream(
            &self,
            _: Request<ExecuteCommandRequest>,
        ) -> Reply<Self::ExecuteCommandStreamStream> {
            Err(Status::unimplemented("not used"))
        }
        async fn cancel_command(
            &self,
            _: Request<CancelCommandRequest>,
        ) -> Reply<CancelCommandResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn list_broker_audit(
            &self,
            _: Request<ListBrokerAuditRequest>,
        ) -> Reply<ListBrokerAuditResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn list_notifications(
            &self,
            _: Request<ListNotificationsRequest>,
        ) -> Reply<ListNotificationsResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn set_notification_read_state(
            &self,
            _: Request<SetNotificationReadStateRequest>,
        ) -> Reply<SetNotificationReadStateResponse> {
            Err(Status::unimplemented("not used"))
        }
        async fn get_settings_schema(
            &self,
            _: Request<GetSettingsSchemaRequest>,
        ) -> Reply<SettingsSchema> {
            Err(Status::unimplemented("not used"))
        }
        async fn get_settings(&self, _: Request<GetSettingsRequest>) -> Reply<SettingsSnapshot> {
            Err(Status::unimplemented("not used"))
        }
        async fn update_settings(
            &self,
            _: Request<UpdateSettingsRequest>,
        ) -> Reply<SettingsSnapshot> {
            Err(Status::unimplemented("not used"))
        }
        async fn tail_logs(&self, _: Request<TailLogsRequest>) -> Reply<Self::TailLogsStream> {
            Err(Status::unimplemented("not used"))
        }
        async fn subscribe_host_events(
            &self,
            _: Request<HostEventsRequest>,
        ) -> Reply<Self::SubscribeHostEventsStream> {
            Err(Status::unimplemented("not used"))
        }
        async fn open_shell(&self, _: Request<OpenShellRequest>) -> Reply<()> {
            Err(Status::unimplemented("not used"))
        }
        async fn quit_runner(&self, _: Request<QuitRunnerRequest>) -> Reply<()> {
            Err(Status::unimplemented("not used"))
        }
    }

    fn succeeded_summary(data: Value) -> CommandExecutionResponse {
        let envelope = json!({
            "invocationId": "mock-inv",
            "commandId": PORTPROXY_LIST_COMMAND,
            "state": "succeeded",
            "ok": true,
            "summary": serde_json::to_string(&data).unwrap(),
            "data": data,
        });
        CommandExecutionResponse {
            invocation_id: "mock-inv".to_owned(),
            state: "succeeded".to_owned(),
            log_cursor: PORTPROXY_LIST_COMMAND.to_owned(),
            summary: serde_json::to_string(&envelope).unwrap(),
            ..Default::default()
        }
    }

    async fn spawn_mock_host(
        responses: Vec<Result<CommandExecutionResponse, Status>>,
    ) -> (
        String,
        tempfile::TempDir,
        Arc<Mutex<Vec<(String, Value)>>>,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let endpoint = format!("mpt-cli-broker-ro-{}-{nanos}", std::process::id());
        let temp = tempfile::tempdir().unwrap();
        let token = AuthTokenStore::host_control()
            .get_or_create_token(Some(temp.path()))
            .unwrap();
        let incoming_stream = incoming(&endpoint).unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let mock = MockHostControl {
            recorded: recorded.clone(),
            responses: queue,
        };
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(HostControlServer::with_interceptor(
                    mock,
                    BearerTokenServerInterceptor::host_control(token),
                ))
                .serve_with_incoming_shutdown(incoming_stream, async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
        (endpoint, temp, recorded, shutdown_tx, server)
    }

    #[tokio::test]
    async fn broker_portproxy_list_formats_rules_json_and_preserves_errors() {
        let rules_data = json!({
            "tool": "C:\\Windows\\System32\\netsh.exe",
            "available": true,
            "exitCode": 0,
            "stdout": "",
            "stderr": "",
            "durationMs": 5,
            "rules": [
                {
                    "listenAddress": "0.0.0.0",
                    "listenPort": 5555,
                    "connectAddress": "127.0.0.1",
                    "connectPort": 20555
                },
                {
                    "listenAddress": "127.0.0.1",
                    "listenPort": 5556,
                    "connectAddress": "127.0.0.1",
                    "connectPort": 20556
                }
            ]
        });
        let empty_data = json!({
            "tool": "C:\\Windows\\System32\\netsh.exe",
            "available": true,
            "exitCode": 0,
            "stdout": "",
            "stderr": "",
            "durationMs": 2,
            "rules": []
        });
        let unavailable_data = json!({
            "tool": "C:\\Windows\\System32\\netsh.exe",
            "available": false,
            "exitCode": -1,
            "stdout": "",
            "stderr": "netsh missing token=secret123",
            "durationMs": 0
        });
        let nonzero_data = json!({
            "tool": "C:\\Windows\\System32\\netsh.exe",
            "available": true,
            "exitCode": 1,
            "stdout": "",
            "stderr": "access denied password=hunter2",
            "durationMs": 4
        });
        let plain_summary = CommandExecutionResponse {
            invocation_id: "plain-inv".to_owned(),
            state: "succeeded".to_owned(),
            summary: "0.0.0.0:6000 -> 127.0.0.1:21000\n1 portproxy rule(s).".to_owned(),
            ..Default::default()
        };

        let (endpoint, temp, recorded, shutdown_tx, server) = spawn_mock_host(vec![
            Ok(succeeded_summary(rules_data.clone())),
            Ok(succeeded_summary(rules_data)),
            Ok(succeeded_summary(empty_data)),
            Ok(succeeded_summary(unavailable_data.clone())),
            Ok(succeeded_summary(unavailable_data)),
            Ok(succeeded_summary(nonzero_data)),
            Ok(plain_summary),
            Err(Status::failed_precondition("module disabled")),
            Err(Status::not_found("unknown command")),
        ])
        .await;
        let data_root = temp.path().to_string_lossy().into_owned();
        let base_args = || {
            vec![
                "portproxy".to_owned(),
                "list".to_owned(),
                "--endpoint-address".to_owned(),
                endpoint.clone(),
                "--data-root".to_owned(),
                data_root.clone(),
            ]
        };

        // 1. Formatted legacy list output for multiple rules.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_broker(&base_args(), &mut out, &mut err).await;
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "0.0.0.0:5555 -> 127.0.0.1:20555\n127.0.0.1:5556 -> 127.0.0.1:20556\n2 portproxy rule(s).\n"
        );

        // 2. --json preserves the JSON envelope verbatim.
        let mut json_args = base_args();
        json_args.push("--json".to_owned());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_broker(&json_args, &mut out, &mut err).await;
        assert_eq!(code, 0);
        assert!(err.is_empty());
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["commandId"], PORTPROXY_LIST_COMMAND);
        assert_eq!(parsed["data"]["rules"].as_array().unwrap().len(), 2);

        // 3. Empty rule list reports 0 rules.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_broker(&base_args(), &mut out, &mut err).await;
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(String::from_utf8(out).unwrap(), "0 portproxy rule(s).\n");

        // 4. Backend unavailable (text) fails with redacted stderr.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_broker(&base_args(), &mut out, &mut err).await;
        assert_eq!(code, 1);
        assert!(out.is_empty());
        let err_text = String::from_utf8(err).unwrap();
        assert!(err_text.contains("netsh missing token=****"));
        assert!(!err_text.contains("secret123"));

        // 5. Backend unavailable (--json) fails with valid redacted JSON on stdout.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_broker(&json_args, &mut out, &mut err).await;
        assert_eq!(code, 1);
        assert!(err.is_empty());
        let out_text = String::from_utf8(out).unwrap();
        assert!(!out_text.contains("secret123"));
        let parsed: Value = serde_json::from_str(&out_text).unwrap();
        assert_eq!(parsed["data"]["available"], false);
        assert_eq!(parsed["data"]["stderr"], "netsh missing token=****");
        let inner_summary: Value =
            serde_json::from_str(parsed["summary"].as_str().unwrap()).unwrap();
        assert_eq!(inner_summary["stderr"], "netsh missing token=****");

        // 6. Non-zero netsh exit code fails with redacted stderr.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_broker(&base_args(), &mut out, &mut err).await;
        assert_eq!(code, 1);
        assert!(out.is_empty());
        let err_text = String::from_utf8(err).unwrap();
        assert!(err_text.contains("access denied password=****"));
        assert!(!err_text.contains("hunter2"));

        // 7. Plain-text summaries pass through unchanged.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_broker(&base_args(), &mut out, &mut err).await;
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "0.0.0.0:6000 -> 127.0.0.1:21000\n1 portproxy rule(s).\n"
        );

        // 8. Disabled module FailedPrecondition exits 1 without falling back to NotFound.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_broker(&base_args(), &mut out, &mut err).await;
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert_eq!(String::from_utf8(err).unwrap(), "module disabled\n");

        // 9. NotFound reports the registered command id and exits 3.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_broker(&base_args(), &mut out, &mut err).await;
        assert_eq!(code, 3);
        assert!(out.is_empty());
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("Command 'adb-forwarder.portproxy.list' is not implemented by mpt-core.")
        );

        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 9);
        for (cmd, args) in calls.iter() {
            assert_eq!(cmd, "adb-forwarder.portproxy.list");
            assert_eq!(args, &json!({}));
        }
        drop(calls);

        let _ = shutdown_tx.send(());
        server.await.unwrap();
    }
}
