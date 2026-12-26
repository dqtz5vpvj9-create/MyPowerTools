//! Local-IPC gRPC clients for Runner `HostControl` and `ServiceManager` built on `mpt-protocol`.
//!
//! Uses OS-native named pipes (Windows) or Unix domain sockets (macOS/Linux) only; TCP/HTTP
//! endpoints are rejected by `mpt_protocol::ipc`.

use mpt_protocol::host::host_control_client::HostControlClient as ProtoHostControlClient;
use mpt_protocol::service::service_manager_client::ServiceManagerClient as ProtoServiceManagerClient;
use mpt_protocol::{
    AuthTokenStore, BearerTokenClientInterceptor, CallerToolInterceptor,
    SERVICE_MANAGER_ENDPOINT_ENV, connect_with_timeout, default_host_control_endpoint,
    default_service_manager_endpoint, host, json_to_struct, service,
};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::{Request, Status, Streaming};

/// Primary env var overriding the Runner HostControl IPC endpoint (matches `mpt-core`).
pub const HOST_CONTROL_ENDPOINT_PRIMARY_ENV: &str = "MPT_HOSTCONTROL_ENDPOINT";

/// Legacy env var overriding the Runner HostControl IPC endpoint address.
pub const HOST_CONTROL_ENDPOINT_ENV: &str = "MPT_ENDPOINT_ADDRESS";

/// Default unary RPC timeout matching `HostControlClient.cs` / `ServiceManagerAdminClient.cs`.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// Default connect timeout for ServiceManager matching `ServiceManagerAdminClient.cs`.
pub const SERVICE_MANAGER_CONNECT_TIMEOUT: Duration = Duration::from_millis(2500);

/// Default connect timeout for Runner HostControl.
pub const HOST_CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Shared error message when the HostControl bearer token is absent.
pub const MISSING_RUNNER_TOKEN_MESSAGE: &str =
    "Runner authentication token is missing. Start the existing Runner and use its --data-root.";

/// Resolves the Runner HostControl endpoint with precedence:
/// explicit CLI flag > `MPT_HOSTCONTROL_ENDPOINT` > `MPT_ENDPOINT_ADDRESS` > platform default.
pub fn resolve_host_control_endpoint(explicit: Option<&str>) -> String {
    let primary_env = std::env::var(HOST_CONTROL_ENDPOINT_PRIMARY_ENV).ok();
    let legacy_env = std::env::var(HOST_CONTROL_ENDPOINT_ENV).ok();
    resolve_host_control_endpoint_from(explicit, primary_env.as_deref(), legacy_env.as_deref())
}

/// Pure helper resolving HostControl endpoint precedence without mutating process env.
pub fn resolve_host_control_endpoint_from(
    explicit: Option<&str>,
    hostcontrol_env: Option<&str>,
    endpoint_addr_env: Option<&str>,
) -> String {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| hostcontrol_env.map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| endpoint_addr_env.map(str::trim).filter(|s| !s.is_empty()))
        .map(ToOwned::to_owned)
        .unwrap_or_else(default_host_control_endpoint)
}

/// Resolves the ServiceManager endpoint with precedence:
/// explicit CLI flag > `MPT_SERVICEMANAGER_ENDPOINT` > platform default.
pub fn resolve_service_manager_endpoint(explicit: Option<&str>) -> String {
    let env_val = std::env::var(SERVICE_MANAGER_ENDPOINT_ENV).ok();
    resolve_service_manager_endpoint_from(explicit, env_val.as_deref())
}

/// Pure helper resolving ServiceManager endpoint precedence without mutating process env.
pub fn resolve_service_manager_endpoint_from(
    explicit: Option<&str>,
    servicemanager_env: Option<&str>,
) -> String {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| servicemanager_env.map(str::trim).filter(|s| !s.is_empty()))
        .map(ToOwned::to_owned)
        .unwrap_or_else(default_service_manager_endpoint)
}

/// Reads the shared HostControl bearer token from `data_root` (or trimmed `MPT_DATA_ROOT` / default).
pub fn read_host_control_token(data_root: Option<&Path>) -> Option<String> {
    let owned_default = if data_root.is_none() {
        crate::paths::default_data_root()
    } else {
        None
    };
    let effective = data_root.or(owned_default.as_deref());
    AuthTokenStore::host_control().try_read_token(effective)
}

/// Reads the shared ServiceManager bearer token from `data_root` (or trimmed `MPT_DATA_ROOT` / default).
pub fn read_service_manager_token(data_root: Option<&Path>) -> Option<String> {
    let owned_default = if data_root.is_none() {
        crate::paths::default_data_root()
    } else {
        None
    };
    let effective = data_root.or(owned_default.as_deref());
    AuthTokenStore::service_manager().try_read_token(effective)
}

/// Generates a 32-character lowercase hexadecimal invocation id (matching `Guid.NewGuid("N")`).
pub fn new_invocation_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let (secs, nanos) = crate::time_util::now_utc();
    let pid = std::process::id() as u64;
    let hi = ((secs as u64).rotate_left(16)) ^ ((nanos as u64) << 12) ^ pid;
    let lo = (seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)) ^ (nanos as u64).rotate_left(32);
    format!("{hi:016x}{lo:016x}")
}

/// Authenticated tonic client for Runner `HostControl` over OS-native local IPC.
#[derive(Clone)]
pub struct HostControlClient {
    inner: ProtoHostControlClient<InterceptedService<Channel, BearerTokenClientInterceptor>>,
}

impl HostControlClient {
    /// Connects using the explicit or default endpoint and shared HostControl token store.
    pub async fn connect(
        endpoint: Option<&str>,
        data_root: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let token = read_host_control_token(data_root)
            .ok_or_else(|| anyhow::anyhow!(MISSING_RUNNER_TOKEN_MESSAGE))?;
        let address = resolve_host_control_endpoint(endpoint);
        Self::connect_with_token(&address, &token, HOST_CONTROL_CONNECT_TIMEOUT).await
    }

    /// Connects to an explicit local IPC endpoint using an already-read bearer token.
    pub async fn connect_with_token(
        address: &str,
        token: &str,
        connect_timeout: Duration,
    ) -> anyhow::Result<Self> {
        let channel = connect_with_timeout(address, connect_timeout).await?;
        let interceptor = BearerTokenClientInterceptor::host_control(token.to_owned());
        Ok(Self {
            inner: ProtoHostControlClient::with_interceptor(channel, interceptor),
        })
    }

    pub async fn ping(&mut self, timeout: Duration) -> Result<host::PingResponse, Status> {
        let client_id = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "mpt-cli".to_owned());
        let mut req = Request::new(host::PingRequest { client_id });
        req.set_timeout(timeout);
        Ok(self.inner.ping(req).await?.into_inner())
    }

    pub async fn list_tools(
        &mut self,
        include_disabled: bool,
    ) -> Result<host::ListToolsResponse, Status> {
        let mut req = Request::new(host::ListToolsRequest { include_disabled });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.list_tools(req).await?.into_inner())
    }

    pub async fn get_tool(&mut self, tool_id: &str) -> Result<host::ToolDescriptor, Status> {
        let mut req = Request::new(host::GetToolRequest {
            tool_id: tool_id.to_owned(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.get_tool(req).await?.into_inner())
    }

    pub async fn refresh_tools(&mut self) -> Result<host::ListToolsResponse, Status> {
        let mut req = Request::new(host::RefreshToolsRequest {});
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.refresh_tools(req).await?.into_inner())
    }

    pub async fn list_packages(
        &mut self,
        include_disabled: bool,
    ) -> Result<host::ListPackagesResponse, Status> {
        let mut req = Request::new(host::ListPackagesRequest { include_disabled });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.list_packages(req).await?.into_inner())
    }

    pub async fn install_package(
        &mut self,
        source_directory: &str,
    ) -> Result<host::PackageOperationResult, Status> {
        let mut req = Request::new(host::InstallPackageRequest {
            source_directory: source_directory.to_owned(),
        });
        req.set_timeout(Duration::from_secs(60));
        Ok(self.inner.install_package(req).await?.into_inner())
    }

    pub async fn repair_package(
        &mut self,
        package_id: &str,
    ) -> Result<host::PackageOperationResult, Status> {
        let mut req = Request::new(host::PackageOperationRequest {
            package_id: package_id.to_owned(),
        });
        req.set_timeout(Duration::from_secs(60));
        Ok(self.inner.repair_package(req).await?.into_inner())
    }

    pub async fn uninstall_package(
        &mut self,
        package_id: &str,
    ) -> Result<host::PackageOperationResult, Status> {
        let mut req = Request::new(host::PackageOperationRequest {
            package_id: package_id.to_owned(),
        });
        req.set_timeout(Duration::from_secs(60));
        Ok(self.inner.uninstall_package(req).await?.into_inner())
    }

    pub async fn rollback_package(
        &mut self,
        package_id: &str,
    ) -> Result<host::PackageOperationResult, Status> {
        let mut req = Request::new(host::PackageOperationRequest {
            package_id: package_id.to_owned(),
        });
        req.set_timeout(Duration::from_secs(60));
        Ok(self.inner.rollback_package(req).await?.into_inner())
    }

    pub async fn list_modules(
        &mut self,
        include_disabled: bool,
    ) -> Result<host::ListModulesResponse, Status> {
        let mut req = Request::new(host::ListModulesRequest { include_disabled });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.list_modules(req).await?.into_inner())
    }

    pub async fn get_module_detail(
        &mut self,
        module_id: &str,
    ) -> Result<host::ModuleDetail, Status> {
        let mut req = Request::new(host::GetModuleDetailRequest {
            module_id: module_id.to_owned(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.get_module_detail(req).await?.into_inner())
    }

    pub async fn get_settings_schema(
        &mut self,
        module_id: &str,
    ) -> Result<host::SettingsSchema, Status> {
        let mut req = Request::new(host::GetSettingsSchemaRequest {
            module_id: module_id.to_owned(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.get_settings_schema(req).await?.into_inner())
    }

    pub async fn get_settings(
        &mut self,
        module_id: &str,
    ) -> Result<host::SettingsSnapshot, Status> {
        let mut req = Request::new(host::GetSettingsRequest {
            module_id: module_id.to_owned(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.get_settings(req).await?.into_inner())
    }

    pub async fn update_settings(
        &mut self,
        module_id: &str,
        expected_revision: u64,
        patch: &Value,
    ) -> Result<host::SettingsSnapshot, Status> {
        let mut req = Request::new(host::UpdateSettingsRequest {
            module_id: module_id.to_owned(),
            expected_revision,
            patch: Some(json_to_struct(patch)),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.update_settings(req).await?.into_inner())
    }

    pub async fn set_module_enabled(
        &mut self,
        module_id: &str,
        enabled: bool,
    ) -> Result<host::ModuleDetail, Status> {
        let mut req = Request::new(host::SetModuleEnabledRequest {
            module_id: module_id.to_owned(),
            enabled,
        });
        req.set_timeout(Duration::from_secs(60));
        Ok(self.inner.set_module_enabled(req).await?.into_inner())
    }

    pub async fn list_commands(
        &mut self,
        query: &str,
        include_dynamic: bool,
    ) -> Result<host::ListCommandsResponse, Status> {
        let mut req = Request::new(host::ListCommandsRequest {
            query: query.to_owned(),
            include_dynamic,
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.list_commands(req).await?.into_inner())
    }

    pub async fn execute_command(
        &mut self,
        invocation_id: &str,
        command_id: &str,
        args: &Value,
    ) -> Result<host::CommandExecutionResponse, Status> {
        // Runner owns each command's execution deadline; do not impose a short client cap.
        let req = Request::new(host::ExecuteCommandRequest {
            invocation_id: invocation_id.to_owned(),
            command_id: command_id.to_owned(),
            args: Some(json_to_struct(args)),
        });
        Ok(self.inner.execute_command(req).await?.into_inner())
    }

    pub async fn execute_command_stream(
        &mut self,
        invocation_id: &str,
        command_id: &str,
        args: &Value,
    ) -> Result<Streaming<host::CommandExecutionEvent>, Status> {
        let req = Request::new(host::ExecuteCommandRequest {
            invocation_id: invocation_id.to_owned(),
            command_id: command_id.to_owned(),
            args: Some(json_to_struct(args)),
        });
        Ok(self.inner.execute_command_stream(req).await?.into_inner())
    }

    pub async fn cancel_command(
        &mut self,
        invocation_id: &str,
    ) -> Result<host::CancelCommandResponse, Status> {
        let mut req = Request::new(host::CancelCommandRequest {
            invocation_id: invocation_id.to_owned(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.cancel_command(req).await?.into_inner())
    }

    pub async fn get_runtime_diagnostics(&mut self) -> Result<host::RuntimeDiagnostics, Status> {
        let mut req = Request::new(host::RuntimeDiagnosticsRequest {});
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.get_runtime_diagnostics(req).await?.into_inner())
    }

    pub async fn restart_runtime_process(
        &mut self,
        transport_kind: &str,
        pool_key: &str,
    ) -> Result<host::RuntimeProcessRestartResult, Status> {
        let mut req = Request::new(host::RestartRuntimeProcessRequest {
            transport_kind: transport_kind.to_owned(),
            pool_key: pool_key.to_owned(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.restart_runtime_process(req).await?.into_inner())
    }

    pub async fn set_runtime_process_restart_policy(
        &mut self,
        transport_kind: &str,
        pool_key: &str,
        paused: bool,
        reason: &str,
        source: &str,
        expires_at: Option<prost_types::Timestamp>,
    ) -> Result<host::RuntimeProcessPolicyResult, Status> {
        let mut req = Request::new(host::SetRuntimeProcessRestartPolicyRequest {
            transport_kind: transport_kind.to_owned(),
            pool_key: pool_key.to_owned(),
            paused,
            reason: reason.to_owned(),
            source: source.to_owned(),
            expires_at,
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self
            .inner
            .set_runtime_process_restart_policy(req)
            .await?
            .into_inner())
    }

    pub async fn list_broker_audit(
        &mut self,
        limit: u32,
        module_id: &str,
        action_id: &str,
    ) -> Result<host::ListBrokerAuditResponse, Status> {
        let mut req = Request::new(host::ListBrokerAuditRequest {
            module_id: module_id.to_owned(),
            action_id: action_id.to_owned(),
            limit: limit.max(1),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.list_broker_audit(req).await?.into_inner())
    }

    pub async fn subscribe_host_events(
        &mut self,
        last_event_seq: u64,
    ) -> Result<Streaming<host::HostEvent>, Status> {
        let req = Request::new(host::HostEventsRequest { last_event_seq });
        Ok(self.inner.subscribe_host_events(req).await?.into_inner())
    }
}

/// Combined client interceptor attaching the ServiceManager bearer token and optional caller tool scope.
#[derive(Clone)]
pub struct ServiceAuthInterceptor {
    auth: BearerTokenClientInterceptor,
    caller_tool: Option<CallerToolInterceptor>,
}

impl ServiceAuthInterceptor {
    pub fn new(token: String, caller_tool: Option<CallerToolInterceptor>) -> Self {
        Self {
            auth: BearerTokenClientInterceptor::service_manager(token),
            caller_tool,
        }
    }
}

impl Interceptor for ServiceAuthInterceptor {
    fn call(&mut self, request: Request<()>) -> Result<Request<()>, Status> {
        let request = self.auth.call(request)?;
        match &mut self.caller_tool {
            Some(scope) => scope.call(request),
            None => Ok(request),
        }
    }
}

/// Authenticated tonic client for `ServiceManager` over OS-native local IPC.
#[derive(Clone)]
pub struct ServiceManagerAdminClient {
    inner: ProtoServiceManagerClient<InterceptedService<Channel, ServiceAuthInterceptor>>,
}

impl ServiceManagerAdminClient {
    /// Connects using the explicit or default endpoint and shared ServiceManager token store.
    pub async fn connect(
        endpoint: Option<&str>,
        data_root: Option<&Path>,
        caller_tool_id: Option<&str>,
    ) -> anyhow::Result<Self> {
        let token = read_service_manager_token(data_root).ok_or_else(|| {
            anyhow::anyhow!(
                "ServiceManager authentication token is missing. Start ServiceManager and check --data-root."
            )
        })?;
        let address = resolve_service_manager_endpoint(endpoint);
        let scope = match caller_tool_id.filter(|s| !s.trim().is_empty()) {
            Some(id) => Some(CallerToolInterceptor::new(id)?),
            None => None,
        };
        let channel = connect_with_timeout(&address, SERVICE_MANAGER_CONNECT_TIMEOUT).await?;
        let interceptor = ServiceAuthInterceptor::new(token, scope);
        Ok(Self {
            inner: ProtoServiceManagerClient::with_interceptor(channel, interceptor),
        })
    }

    pub async fn list_units(
        &mut self,
        tool_id: &str,
        state: service::UnitState,
    ) -> Result<service::ListUnitsResponse, Status> {
        let mut req = Request::new(service::ListUnitsRequest {
            tool_id: tool_id.to_owned(),
            state: state as i32,
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.list_units(req).await?.into_inner())
    }

    pub async fn get_unit(&mut self, unit_id: &str) -> Result<service::UnitSnapshot, Status> {
        let mut req = Request::new(service::GetUnitRequest {
            unit_id: unit_id.to_owned(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.get_unit(req).await?.into_inner())
    }

    pub async fn start(&mut self, unit_id: &str) -> Result<service::UnitSnapshot, Status> {
        let mut req = Request::new(service::UnitOpRequest {
            unit_id: unit_id.to_owned(),
            caller_tool_id: String::new(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.start(req).await?.into_inner())
    }

    pub async fn stop(&mut self, unit_id: &str) -> Result<service::UnitSnapshot, Status> {
        let mut req = Request::new(service::UnitOpRequest {
            unit_id: unit_id.to_owned(),
            caller_tool_id: String::new(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.stop(req).await?.into_inner())
    }

    pub async fn restart(&mut self, unit_id: &str) -> Result<service::UnitSnapshot, Status> {
        let mut req = Request::new(service::UnitOpRequest {
            unit_id: unit_id.to_owned(),
            caller_tool_id: String::new(),
        });
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.restart(req).await?.into_inner())
    }

    pub async fn reload(&mut self) -> Result<service::ReloadResponse, Status> {
        let mut req = Request::new(service::ReloadRequest {});
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.reload(req).await?.into_inner())
    }

    pub async fn shutdown(&mut self) -> Result<bool, Status> {
        let mut req = Request::new(service::ShutdownRequest {});
        req.set_timeout(DEFAULT_RPC_TIMEOUT);
        Ok(self.inner.shutdown(req).await?.into_inner().ok)
    }

    pub async fn tail_logs(
        &mut self,
        unit_id: &str,
        tail_lines: u32,
    ) -> Result<Streaming<service::LogEntry>, Status> {
        let req = Request::new(service::TailLogsRequest {
            unit_id: unit_id.to_owned(),
            tail_lines,
        });
        Ok(self.inner.tail_logs(req).await?.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_precedence_accepts_hostcontrol_and_legacy_env_vars() {
        assert_eq!(
            resolve_host_control_endpoint_from(
                Some(" explicit.pipe "),
                Some("primary.pipe"),
                Some("legacy.pipe"),
            ),
            "explicit.pipe"
        );
        assert_eq!(
            resolve_host_control_endpoint_from(
                Some("   "),
                Some(" primary.pipe "),
                Some("legacy.pipe"),
            ),
            "primary.pipe"
        );
        assert_eq!(
            resolve_host_control_endpoint_from(None, Some(""), Some(" legacy.pipe ")),
            "legacy.pipe"
        );
        assert_eq!(
            resolve_host_control_endpoint_from(None, None, Some("   ")),
            default_host_control_endpoint()
        );

        assert_eq!(
            resolve_service_manager_endpoint_from(Some(" svc.flag "), Some("svc.env")),
            "svc.flag"
        );
        assert_eq!(
            resolve_service_manager_endpoint_from(Some(" "), Some(" svc.env ")),
            "svc.env"
        );
        assert_eq!(
            resolve_service_manager_endpoint_from(None, Some("   ")),
            default_service_manager_endpoint()
        );
    }

    #[test]
    fn token_lookup_reads_from_isolated_data_root() {
        let nanos = crate::time_util::now_utc().1;
        let root = std::env::temp_dir().join(format!(
            "mpt-cli-token-{}-{nanos}",
            std::process::id()
        ));
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let host_tok = "h".repeat(40);
        let svc_tok = "s".repeat(40);
        std::fs::write(state.join("hostcontrol.token"), &host_tok).unwrap();
        std::fs::write(state.join("servicemanager.token"), &svc_tok).unwrap();

        assert_eq!(read_host_control_token(Some(&root)).as_deref(), Some(host_tok.as_str()));
        assert_eq!(read_service_manager_token(Some(&root)).as_deref(), Some(svc_tok.as_str()));

        let _ = std::fs::remove_dir_all(&root);
    }
}
