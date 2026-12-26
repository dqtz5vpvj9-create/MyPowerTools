//! Production bridge wiring `mpt-remote-tool-gateway` into `mpt-core`.
//!
//! - Uses `mpt_transfer_cloud::OsSecretStore` (scoped to `self.root`) via [`OsVaultAdapter`];
//!   never falls back to plaintext files if the OS credential vault is unavailable.
//! - Uses [`CoreGatewayDispatcher`] for typed, in-process dispatch against `Core::catalog`,
//!   `Core::dispatch`, and `Core::commands.cancel` with exact HostControl wire translation.
//! - Forwards redacted gateway change events (`listener.changed`, `grants.changed`,
//!   `confirmation.changed`, `invocation.changed`) into `Core::events`.
//! - Preserves narrow per-device authorization, desktop confirmation gates, cancellation binding
//!   by `invocation_id`, and rejects unregistered commands, management commands, `desktop.*`,
//!   raw shell execution types, and direct elevation.

use std::path::PathBuf;
use std::sync::Arc;

use crate::Core;
use anyhow::{Result, bail};
use mpt_protocol::host::{
    CancelCommandResponse, CommandExecutionResponse, CommandItem, ExecuteCommandRequest,
    ToolDescriptor,
};
use mpt_protocol::{json_to_struct, struct_to_json};
use mpt_remote_tool_gateway::policy::{self, ConfirmationRequirement};
use mpt_remote_tool_gateway::redaction::{bound_details, bound_text, redact_text};
use mpt_remote_tool_gateway::wire::{
    self, ControlCommandParameter, ControlInvocationResult, error_codes,
};
use mpt_remote_tool_gateway::{
    BoxFuture, CoreDispatcher, EventSink, GatewayError, GatewayHandle, HostCancellation,
    HostCatalog, HostCommandDescriptor, HostExecutionEvent, HostToolDescriptor, SecretStore,
};
use mpt_transfer_cloud::{OsSecretStore, SecretStore as CloudSecretStore};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use tonic::{Code, Status};

const GATEWAY_STATE_REL_PATH: &str = "state/tools/remote-tool-gateway";
const CORE_LISTENER_KEY: &str = "mpt-core";

impl Core {
    /// Attaches the production OS credential vault, typed core dispatcher, and host-event
    /// forwarder to the gateway handle rooted at `self.root.join("state/tools/remote-tool-gateway")`.
    ///
    /// Does not bind any socket, touch the OS vault, or create files on disk until the user
    /// explicitly opens or enables the gateway via `mpt_remote_tool_gateway::{execute, run}`.
    pub(crate) async fn attach_gateway(&self) -> Result<()> {
        let vault: Arc<dyn CloudSecretStore> = Arc::new(OsSecretStore::for_root(&self.root));
        let handle = mpt_remote_tool_gateway::shared_handle(&self.gateway_root());
        self.attach_gateway_inner(vault, &handle).await
    }

    /// Shuts down the gateway listener, flushes its redacted audit log, clears host-event
    /// listeners, resets the dispatcher to fail-closed, and releases the handle from the registry.
    pub(crate) async fn detach_gateway(&self) {
        let gateway_root = self.gateway_root();
        mpt_remote_tool_gateway::shutdown(&gateway_root).await;
    }

    fn gateway_root(&self) -> PathBuf {
        self.root.join(GATEWAY_STATE_REL_PATH)
    }

    async fn attach_gateway_inner(
        &self,
        vault: Arc<dyn CloudSecretStore>,
        handle: &Arc<GatewayHandle>,
    ) -> Result<()> {
        if self.shutdown.is_cancelled() {
            bail!("核心已停止，无法挂载远程工具网关。");
        }
        let secret_adapter: Arc<dyn SecretStore> = Arc::new(OsVaultAdapter::new(vault));
        let dispatcher: Arc<dyn CoreDispatcher> =
            Arc::new(CoreGatewayDispatcher::new(self.clone()));

        handle.set_secret_store(secret_adapter).await;
        handle.set_dispatcher(dispatcher).await;

        let events = Arc::clone(&self.events);
        handle
            .set_change_listener(
                CORE_LISTENER_KEY,
                Arc::new(move |event_type, payload| {
                    let topic = format!("{}.{event_type}", wire::MODULE_ID);
                    events.publish(wire::MODULE_ID, &topic, payload.clone());
                }),
            )
            .await;
        Ok(())
    }
}

/// Adapts synchronous platform OS credential storage (`mpt_transfer_cloud::SecretStore`) to
/// the gateway's async [`SecretStore`] trait off the Tokio reactor. Fails closed on invalid
/// identifiers, empty secret values, vault errors, or task join failures.
struct OsVaultAdapter {
    store: Arc<dyn CloudSecretStore>,
}

impl OsVaultAdapter {
    fn new(store: Arc<dyn CloudSecretStore>) -> Self {
        Self { store }
    }

    fn validate_key(module_id: &str, name: &str) -> Result<()> {
        if !wire::is_safe_id(module_id, 80) || !wire::is_safe_id(name, 120) {
            bail!("无效的凭据标识符，已拒绝访问凭据库。");
        }
        Ok(())
    }
}

impl SecretStore for OsVaultAdapter {
    fn save(
        &self,
        module_id: String,
        name: String,
        value: String,
    ) -> BoxFuture<'static, Result<()>> {
        let store = Arc::clone(&self.store);
        Box::pin(async move {
            Self::validate_key(&module_id, &name)?;
            if value.is_empty() {
                bail!("设备授权凭据为空，已拒绝写入凭据库。");
            }
            tokio::task::spawn_blocking(move || store.save(&module_id, &name, &value))
                .await
                .map_err(|_| anyhow::anyhow!("平台凭据库任务异常中止。"))?
        })
    }

    fn read(&self, module_id: String, name: String) -> BoxFuture<'static, Result<Option<String>>> {
        let store = Arc::clone(&self.store);
        Box::pin(async move {
            Self::validate_key(&module_id, &name)?;
            tokio::task::spawn_blocking(move || store.read(&module_id, &name))
                .await
                .map_err(|_| anyhow::anyhow!("平台凭据库任务异常中止。"))?
        })
    }

    fn delete(&self, module_id: String, name: String) -> BoxFuture<'static, Result<()>> {
        let store = Arc::clone(&self.store);
        Box::pin(async move {
            Self::validate_key(&module_id, &name)?;
            tokio::task::spawn_blocking(move || store.delete(&module_id, &name))
                .await
                .map_err(|_| anyhow::anyhow!("平台凭据库任务异常中止。"))?
        })
    }
}

/// In-process production [`CoreDispatcher`] backed directly by `mpt-core`.
struct CoreGatewayDispatcher {
    core: Core,
}

impl CoreGatewayDispatcher {
    fn new(core: Core) -> Self {
        Self { core }
    }

    fn build_catalog(&self) -> HostCatalog {
        let catalog = self.core.catalog.read();
        let tools = catalog
            .visible(false)
            .take(wire::MAX_CATALOG_TOOLS)
            .map(|tool| map_tool(&catalog.descriptor(tool)))
            .collect();
        let commands = catalog
            .commands("")
            .into_iter()
            .take(wire::MAX_CATALOG_COMMANDS)
            .map(|cmd| map_command(&cmd))
            .collect();
        HostCatalog { tools, commands }
    }

    fn resolve_executable_command(
        &self,
        command_id: &str,
    ) -> std::result::Result<HostCommandDescriptor, GatewayError> {
        if command_id.is_empty()
            || command_id.len() > wire::MAX_COMMAND_ID_LENGTH
            || command_id.chars().any(char::is_control)
        {
            return Err(GatewayError::new(
                error_codes::BAD_REQUEST,
                "commandId 无效。",
                false,
            ));
        }

        if policy::is_gateway_management_command(command_id, "", wire::MODULE_ID) {
            return Err(GatewayError::new(
                error_codes::FORBIDDEN,
                "网关自身的授权与管理命令不能通过网络执行。",
                false,
            ));
        }

        if command_id.starts_with("desktop.") {
            return Err(GatewayError::new(
                error_codes::FORBIDDEN,
                "桌面内部控制命令不能通过远程网关执行。",
                false,
            ));
        }

        let (enabled_cmd, disabled_match) = {
            let catalog = self.core.catalog.read();
            let enabled = catalog
                .commands("")
                .into_iter()
                .find(|item| item.command_id == command_id)
                .map(|item| map_command(&item));
            let disabled = if enabled.is_none() {
                catalog.tools.iter().any(|tool| {
                    !catalog.enabled(tool)
                        && tool.commands.iter().any(|c| c["id"].as_str() == Some(command_id))
                })
            } else {
                false
            };
            (enabled, disabled)
        };

        let Some(desc) = enabled_cmd else {
            return if disabled_match {
                Err(GatewayError::new(
                    "failed-precondition",
                    "所属模块已停用，无法执行该命令。",
                    false,
                ))
            } else {
                Err(GatewayError::new(
                    error_codes::COMMAND_NOT_FOUND,
                    "未注册的命令不能通过远程网关执行。",
                    false,
                ))
            };
        };

        if policy::is_gateway_management_command(&desc.command_id, &desc.module_id, wire::MODULE_ID)
        {
            return Err(GatewayError::new(
                error_codes::FORBIDDEN,
                "网关自身的授权与管理命令不能通过网络执行。",
                false,
            ));
        }

        if policy::is_forbidden_execution_type(&desc) {
            return Err(GatewayError::new(
                error_codes::FORBIDDEN,
                "不允许通过远程网关执行 shell 或直接提权类型命令。",
                false,
            ));
        }

        // Defense in depth: sensitive, desktop-confirmed, elevated, broker, and unsupported
        // approval commands may never run directly on the remote execution stream. Desktop
        // confirmation flows through `confirmation.claim` -> host execution -> `confirmation.resolve`.
        let decision = policy::evaluate(&desc);
        match decision.requirement {
            ConfirmationRequirement::None => {}
            ConfirmationRequirement::Desktop => {
                return Err(GatewayError::new(
                    error_codes::FORBIDDEN,
                    if decision.reason.is_empty() {
                        "此操作需要电脑端确认，不能直接远程执行。"
                    } else {
                        &decision.reason
                    },
                    false,
                ));
            }
            ConfirmationRequirement::Unsupported => {
                return Err(GatewayError::new(
                    error_codes::UNSUPPORTED_CONFIRMATION,
                    &decision.reason,
                    false,
                ));
            }
        }

        if policy::is_elevated(&desc) {
            return Err(GatewayError::new(
                error_codes::ELEVATION_NOT_ALLOWED,
                "需要提权的命令不能跳过电脑确认直接远程执行。",
                false,
            ));
        }

        Ok(desc)
    }
}

impl CoreDispatcher for CoreGatewayDispatcher {
    fn get_catalog(
        &self,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, std::result::Result<HostCatalog, GatewayError>> {
        let core = self.core.clone();
        Box::pin(async move {
            if cancel.is_cancelled() || core.shutdown.is_cancelled() {
                return Err(GatewayError::host_unavailable("核心正在关闭，无法读取目录。"));
            }
            Ok(CoreGatewayDispatcher::new(core).build_catalog())
        })
    }

    fn execute_stream(
        &self,
        invocation_id: String,
        command_id: String,
        args: Map<String, Value>,
        events: EventSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, std::result::Result<(), GatewayError>> {
        let core = self.core.clone();
        Box::pin(async move {
            if cancel.is_cancelled() || core.shutdown.is_cancelled() {
                return Err(GatewayError::host_unavailable("核心正在关闭，拒绝执行。"));
            }
            if !wire::is_safe_id(&invocation_id, wire::MAX_INVOCATION_ID_LENGTH) {
                return Err(GatewayError::new(
                    error_codes::BAD_REQUEST,
                    "invocationId 无效。",
                    false,
                ));
            }
            if serde_json::to_string(&args).map_or(true, |s| s.len() > wire::MAX_REQUEST_BYTES) {
                return Err(GatewayError::new(
                    error_codes::PAYLOAD_TOO_LARGE,
                    "参数超过大小上限。",
                    false,
                ));
            }

            let dispatcher = CoreGatewayDispatcher::new(core.clone());
            dispatcher.resolve_executable_command(&command_id)?;

            let request = ExecuteCommandRequest {
                invocation_id: invocation_id.clone(),
                command_id: command_id.clone(),
                args: Some(json_to_struct(&Value::Object(args))),
            };

            let pending = core.dispatch(request).map_err(map_status_error)?;

            if !events.emit(HostExecutionEvent {
                invocation_id: invocation_id.clone(),
                command_id: command_id.clone(),
                state: wire::states::RUNNING.to_owned(),
                message: "正在电脑上执行。".to_owned(),
                terminal: false,
                final_response: None,
            }) {
                return Ok(());
            }

            let outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(()),
                _ = core.shutdown.cancelled() => return Ok(()),
                res = crate::commands::finish(pending) => res,
            };

            match outcome {
                Ok(reply) => {
                    let mapped = map_execution_response(&reply);
                    let display = if mapped.state == wire::states::SUCCEEDED {
                        if !mapped.summary.is_empty() {
                            mapped.summary.clone()
                        } else {
                            mapped.error_message.clone()
                        }
                    } else if !mapped.error_message.is_empty() {
                        mapped.error_message.clone()
                    } else {
                        mapped.summary.clone()
                    };
                    let _ = events.emit(HostExecutionEvent {
                        invocation_id,
                        command_id,
                        state: mapped.state.clone(),
                        message: bound_text(&display, wire::MAX_MESSAGE_LENGTH),
                        terminal: true,
                        final_response: Some(mapped),
                    });
                    Ok(())
                }
                Err(status) => Err(map_status_error(status)),
            }
        })
    }

    fn cancel(
        &self,
        invocation_id: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, std::result::Result<HostCancellation, GatewayError>> {
        let core = self.core.clone();
        Box::pin(async move {
            if cancel.is_cancelled() || core.shutdown.is_cancelled() {
                return Err(GatewayError::host_unavailable("核心已关闭，无法取消调用。"));
            }
            if !wire::is_safe_id(&invocation_id, wire::MAX_INVOCATION_ID_LENGTH) {
                return Ok(HostCancellation {
                    accepted: false,
                    invocation_id: bound_text(&invocation_id, wire::MAX_INVOCATION_ID_LENGTH),
                    state: "invalid".to_owned(),
                    message: "调用编号无效。".to_owned(),
                });
            }
            let response = core.commands.cancel(invocation_id);
            Ok(map_cancellation(&response))
        })
    }

    fn ping(&self, cancel: CancellationToken) -> BoxFuture<'static, bool> {
        let shutdown = self.core.shutdown.clone();
        Box::pin(async move { !cancel.is_cancelled() && !shutdown.is_cancelled() })
    }
}

fn map_tool(tool: &ToolDescriptor) -> HostToolDescriptor {
    HostToolDescriptor {
        tool_id: bound_text(&tool.tool_id, wire::MAX_TEXT_LENGTH),
        module_id: bound_text(&tool.owner_module_id, wire::MAX_TEXT_LENGTH),
        title: bound_text(&tool.title, wire::MAX_TEXT_LENGTH),
        description: bound_text(&tool.description, wire::MAX_SUMMARY_LENGTH),
        category: bound_text(&tool.category, wire::MAX_TEXT_LENGTH),
        state: bound_text(&tool.state, wire::MAX_TEXT_LENGTH),
        availability: bound_text(&tool.availability, wire::MAX_TEXT_LENGTH),
    }
}

fn map_command(command: &CommandItem) -> HostCommandDescriptor {
    let execution = command.execution.as_ref().and_then(|s| match struct_to_json(s) {
        Value::Object(map) => Some(map),
        _ => None,
    });
    let parameters = command
        .parameters
        .iter()
        .map(|p| ControlCommandParameter {
            id: bound_text(&p.id, wire::MAX_TEXT_LENGTH),
            label: bound_text(&p.label, wire::MAX_TEXT_LENGTH),
            param_type: bound_text(&p.r#type, wire::MAX_TEXT_LENGTH),
            required: p.required,
            default_value: bound_text(&p.default_value, wire::MAX_TEXT_LENGTH),
        })
        .collect();
    let constraints = command
        .constraints
        .iter()
        .map(|c| bound_text(c, wire::MAX_TEXT_LENGTH))
        .collect();

    HostCommandDescriptor {
        command_id: bound_text(&command.command_id, wire::MAX_COMMAND_ID_LENGTH),
        module_id: bound_text(&command.module_id, wire::MAX_TEXT_LENGTH),
        title: bound_text(&command.title, wire::MAX_TEXT_LENGTH),
        subtitle: bound_text(&command.subtitle, wire::MAX_TEXT_LENGTH),
        danger_level: bound_text(&command.danger_level, wire::MAX_TEXT_LENGTH),
        requires_elevation: command.requires_elevation,
        supports_progress: command.supports_progress,
        supports_cancellation: command.supports_cancellation,
        parameters,
        constraints,
        execution,
    }
}

fn map_execution_response(response: &CommandExecutionResponse) -> ControlInvocationResult {
    let error_details = response
        .error_details
        .as_ref()
        .map(|s| struct_to_json(s))
        .and_then(|v| bound_details(Some(v)));
    let redacted_error = redact_text(&response.error_message);
    ControlInvocationResult {
        invocation_id: bound_text(&response.invocation_id, wire::MAX_INVOCATION_ID_LENGTH),
        state: bound_text(&response.state, wire::MAX_TEXT_LENGTH),
        summary: bound_text(&response.summary, wire::MAX_SUMMARY_LENGTH),
        log_cursor: bound_text(&response.log_cursor, wire::MAX_TEXT_LENGTH),
        error_code: bound_text(&response.error_code, wire::MAX_TEXT_LENGTH),
        error_message: bound_text(&redacted_error, wire::MAX_MESSAGE_LENGTH),
        retryable: response.retryable,
        error_details,
    }
}

fn map_cancellation(response: &CancelCommandResponse) -> HostCancellation {
    HostCancellation {
        accepted: response.accepted,
        invocation_id: bound_text(&response.invocation_id, wire::MAX_INVOCATION_ID_LENGTH),
        state: bound_text(&response.state, wire::MAX_TEXT_LENGTH),
        message: bound_text(&redact_text(&response.message), wire::MAX_MESSAGE_LENGTH),
    }
}

fn map_status_error(status: Status) -> GatewayError {
    let (code, retryable) = match status.code() {
        Code::NotFound => (error_codes::COMMAND_NOT_FOUND, false),
        Code::PermissionDenied => (error_codes::FORBIDDEN, false),
        Code::Unauthenticated => (error_codes::UNAUTHORIZED, false),
        Code::AlreadyExists => (error_codes::INVOCATION_EXISTS, false),
        Code::InvalidArgument => (error_codes::BAD_REQUEST, false),
        Code::FailedPrecondition => ("failed-precondition", false),
        Code::ResourceExhausted => (error_codes::BUSY, true),
        Code::Unavailable | Code::DeadlineExceeded | Code::Aborted => {
            (error_codes::HOST_UNAVAILABLE, true)
        }
        Code::Cancelled => ("cancelled", true),
        _ => (error_codes::INTERNAL_ERROR, false),
    };
    let message = bound_text(&redact_text(status.message()), wire::MAX_MESSAGE_LENGTH);
    GatewayError::new(code, message, retryable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use mpt_catalog::Tool;
    use mpt_remote_tool_gateway::wire::commands;
    use mpt_supervisor::Supervisor;
    use mpt_transfer_cloud::MemorySecretStore;
    use serde_json::json;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    struct FailingVault;

    impl CloudSecretStore for FailingVault {
        fn read(&self, _module: &str, _key: &str) -> Result<Option<String>> {
            bail!("OS vault unavailable (simulated)")
        }

        fn save(&self, _module: &str, _key: &str, _value: &str) -> Result<()> {
            bail!("OS vault unavailable (simulated)")
        }

        fn delete(&self, _module: &str, _key: &str) -> Result<()> {
            bail!("OS vault unavailable (simulated)")
        }
    }

    fn test_core(root: &std::path::Path) -> Core {
        Core::with_supervisor(root.to_path_buf(), |specs| {
            Supervisor::new(specs, |_unit, stop| async move {
                stop.cancelled().await;
                Ok(())
            })
        })
        .expect("build test core")
    }

    fn synthetic_tool(id: &str, module: &str, commands: Vec<Value>) -> Arc<Tool> {
        Arc::new(Tool {
            id: id.to_owned(),
            module: module.to_owned(),
            package: module.to_owned(),
            title: format!("Title {id}"),
            description: format!("Desc {id}"),
            category: "Tools".to_owned(),
            icon: "tool".to_owned(),
            version: "0.1.0".to_owned(),
            mac: true,
            primary: "main".to_owned(),
            pages: Vec::new(),
            units: Vec::new(),
            commands,
            shortcuts: Value::Null,
            hotkeys: Value::Null,
            activation: Value::Null,
            schema: Value::Null,
            permissions: Value::Null,
        })
    }

    async fn http_call(
        port: u16,
        method: &str,
        path: &str,
        token: &str,
        body: &str,
    ) -> (u16, Value) {
        let mut raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
        if !token.is_empty() {
            raw.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        raw.push_str("\r\n");
        raw.push_str(body);

        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect loopback");
        stream.write_all(raw.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
            .await
            .expect("http read timeout")
            .unwrap();
        let text = String::from_utf8_lossy(&buf);
        let (head, resp_body) = text.split_once("\r\n\r\n").expect("valid http response");
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let json: Value = serde_json::from_str(resp_body).expect("json body");
        (status, json)
    }

    #[tokio::test]
    async fn os_vault_adapter_roundtrips_validates_and_fails_closed() {
        let mem = OsVaultAdapter::new(MemorySecretStore::new());
        mem.save(
            wire::MODULE_ID.to_owned(),
            "grant-g1".to_owned(),
            "tok-value".to_owned(),
        )
        .await
        .unwrap();
        assert_eq!(
            mem.read(wire::MODULE_ID.to_owned(), "grant-g1".to_owned())
                .await
                .unwrap()
                .as_deref(),
            Some("tok-value")
        );
        mem.delete(wire::MODULE_ID.to_owned(), "grant-g1".to_owned())
            .await
            .unwrap();
        assert_eq!(
            mem.read(wire::MODULE_ID.to_owned(), "grant-g1".to_owned())
                .await
                .unwrap(),
            None
        );

        assert!(
            mem.save("../bad".to_owned(), "grant-g1".to_owned(), "x".to_owned())
                .await
                .is_err()
        );
        assert!(
            mem.save(wire::MODULE_ID.to_owned(), "grant-g1".to_owned(), String::new())
                .await
                .is_err()
        );

        let failing = OsVaultAdapter::new(Arc::new(FailingVault));
        assert!(
            failing
                .save(
                    wire::MODULE_ID.to_owned(),
                    "grant-g1".to_owned(),
                    "secret".to_owned()
                )
                .await
                .is_err()
        );
        assert!(
            failing
                .read(wire::MODULE_ID.to_owned(), "grant-g1".to_owned())
                .await
                .is_err()
        );
        assert!(
            failing
                .delete(wire::MODULE_ID.to_owned(), "grant-g1".to_owned())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn catalog_translation_excludes_disabled_and_maps_parameters_and_execution() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        {
            let mut cat = core.catalog.write();
            cat.tools.push(synthetic_tool(
                "synth-enabled",
                "synth-enabled",
                vec![json!({
                    "id": "synth-enabled.run",
                    "title": "运行",
                    "subtitle": "sub",
                    "danger": "danger",
                    "requiresElevation": true,
                    "supportsProgress": true,
                    "supportsCancellation": true,
                    "constraints": ["requiresElevatedWrites"],
                    "parameters": [{
                        "id": "target",
                        "label": "目标",
                        "type": "string",
                        "required": true,
                        "defaultValue": "default-val"
                    }],
                    "execution": { "type": "module.execute", "approval": "elevated" }
                })],
            ));
            cat.tools.push(synthetic_tool(
                "synth-disabled",
                "synth-disabled",
                vec![json!({ "id": "synth-disabled.op", "title": "停用" })],
            ));
            cat.disabled.insert("synth-disabled".to_owned());
        }

        let dispatcher = CoreGatewayDispatcher::new(core);
        let host_cat = dispatcher
            .get_catalog(CancellationToken::new())
            .await
            .unwrap();
        assert!(host_cat.tools.iter().any(|t| t.tool_id == "synth-enabled"));
        assert!(!host_cat.tools.iter().any(|t| t.tool_id == "synth-disabled"));
        assert!(!host_cat.commands.iter().any(|c| c.command_id == "synth-disabled.op"));

        let cmd = host_cat
            .commands
            .iter()
            .find(|c| c.command_id == "synth-enabled.run")
            .expect("mapped command");
        assert!(cmd.requires_elevation);
        assert!(cmd.supports_progress);
        assert!(cmd.supports_cancellation);
        assert_eq!(cmd.danger_level, "danger");
        assert_eq!(cmd.constraints, vec!["requiresElevatedWrites"]);
        assert_eq!(cmd.parameters.len(), 1);
        assert_eq!(cmd.parameters[0].id, "target");
        assert!(cmd.parameters[0].required);
        assert_eq!(cmd.parameters[0].default_value, "default-val");
        assert_eq!(
            cmd.execution.as_ref().and_then(|e| e.get("approval")).and_then(Value::as_str),
            Some("elevated")
        );
    }

    #[tokio::test]
    async fn execute_stream_rejects_unregistered_management_desktop_shell_and_confirmation_commands()
    {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        {
            let mut cat = core.catalog.write();
            cat.tools.push(synthetic_tool(
                "guard-test",
                "guard-test",
                vec![
                    json!({ "id": "guard-test.danger", "title": "危险", "danger": "danger" }),
                    json!({ "id": "guard-test.elevated", "title": "提权", "requiresElevation": true }),
                    json!({ "id": "guard-test.shell", "title": "Shell", "execution": { "type": "shell" } }),
                    json!({ "id": "guard-test.broker", "title": "Broker", "execution": { "type": "broker.request" } }),
                    json!({ "id": "guard-test.unknown-approval", "title": "未知", "execution": { "approval": "custom-uac" } }),
                ],
            ));
            cat.tools.push(synthetic_tool(
                "guard-disabled",
                "guard-disabled",
                vec![json!({ "id": "guard-disabled.op", "title": "停用" })],
            ));
            cat.disabled.insert("guard-disabled".to_owned());
        }

        let dispatcher = CoreGatewayDispatcher::new(core);
        let run = |inv: &str, cmd: &str| {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            dispatcher.execute_stream(
                inv.to_owned(),
                cmd.to_owned(),
                Map::new(),
                EventSink::new(tx),
                CancellationToken::new(),
            )
        };

        // Prefix-forged command that `mpt_tools::owner` would match must be rejected.
        assert_eq!(
            run("inv-1", "file-transfer.forged-unregistered").await.unwrap_err().code,
            error_codes::COMMAND_NOT_FOUND
        );
        assert_eq!(
            run("inv-2", "remote-tool-gateway.grant.revoke").await.unwrap_err().code,
            error_codes::FORBIDDEN
        );
        assert_eq!(
            run("inv-3", "desktop.autostart").await.unwrap_err().code,
            error_codes::FORBIDDEN
        );
        assert_eq!(
            run("inv-4", "guard-test.danger").await.unwrap_err().code,
            error_codes::FORBIDDEN
        );
        assert_eq!(
            run("inv-5", "guard-test.elevated").await.unwrap_err().code,
            error_codes::FORBIDDEN
        );
        assert_eq!(
            run("inv-6", "guard-test.shell").await.unwrap_err().code,
            error_codes::FORBIDDEN
        );
        assert_eq!(
            run("inv-7", "guard-test.broker").await.unwrap_err().code,
            error_codes::FORBIDDEN
        );
        assert_eq!(
            run("inv-8", "guard-test.unknown-approval").await.unwrap_err().code,
            error_codes::UNSUPPORTED_CONFIRMATION
        );
        assert_eq!(
            run("inv-9", "guard-disabled.op").await.unwrap_err().code,
            "failed-precondition"
        );
        assert_eq!(
            run("bad/id%", "paste-image.inspect").await.unwrap_err().code,
            error_codes::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn execute_stream_translates_real_core_dispatch_failure_and_replay_success() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        let dispatcher = CoreGatewayDispatcher::new(core.clone());

        // Explicit deterministic failure through `core.commands` (no external calls):
        // `paste-image.inspect` now succeeds via `mpt_paste_image::execute`, matching
        // legacy `PasteImageModule.cs`.
        let _ = core
            .commands
            .start(
                ExecuteCommandRequest {
                    invocation_id: "inv-real-fail-1".to_owned(),
                    command_id: "paste-image.inspect".to_owned(),
                    args: Some(json_to_struct(&json!({}))),
                },
                "paste-image".to_owned(),
                core.events.clone(),
                core.logs.clone(),
                core.shutdown.clone(),
                |_| async { Err(anyhow::anyhow!("simulated backend failure")) },
            )
            .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        dispatcher
            .execute_stream(
                "inv-real-fail-1".to_owned(),
                "paste-image.inspect".to_owned(),
                Map::new(),
                EventSink::new(tx),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let running = rx.recv().await.unwrap();
        assert_eq!(running.state, "running");
        assert!(!running.terminal);
        let done = rx.recv().await.unwrap();
        assert!(done.terminal);
        assert_eq!(done.state, "failed");
        assert_eq!(done.message, "simulated backend failure");
        let final_resp = done.final_response.unwrap();
        assert_eq!(final_resp.state, "failed");
        assert_eq!(final_resp.error_code, "MPT_COMMAND_FAILED");
        assert_eq!(final_resp.error_message, "simulated backend failure");

        // Idempotent replay through `core.commands` matches exact args and translates `succeeded`.
        let _ = core
            .commands
            .start(
                ExecuteCommandRequest {
                    invocation_id: "inv-replay-ok-1".to_owned(),
                    command_id: "paste-image.inspect".to_owned(),
                    args: Some(json_to_struct(&json!({}))),
                },
                "paste-image".to_owned(),
                core.events.clone(),
                core.logs.clone(),
                core.shutdown.clone(),
                |_| async { Ok(json!({ "ready": true, "count": 3 })) },
            )
            .unwrap();

        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        dispatcher
            .execute_stream(
                "inv-replay-ok-1".to_owned(),
                "paste-image.inspect".to_owned(),
                Map::new(),
                EventSink::new(tx2),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let _ = rx2.recv().await.unwrap();
        let ok_evt = rx2.recv().await.unwrap();
        assert!(ok_evt.terminal);
        let ok_resp = ok_evt.final_response.unwrap();
        assert_eq!(ok_resp.state, "succeeded");
        let parsed: Value = serde_json::from_str(&ok_resp.summary).unwrap();
        assert_eq!(parsed["ready"], true);
        assert_eq!(parsed["count"], 3);

        // Same invocation_id with different args must return `invocation-exists`.
        let mut diff_args = Map::new();
        diff_args.insert("other".to_owned(), json!(1));
        let (tx3, _rx3) = tokio::sync::mpsc::unbounded_channel();
        let conflict = dispatcher
            .execute_stream(
                "inv-replay-ok-1".to_owned(),
                "paste-image.inspect".to_owned(),
                diff_args,
                EventSink::new(tx3),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(conflict.code, error_codes::INVOCATION_EXISTS);

        // Real `core.dispatch` status error propagation (catalog passes, owner lookup rejects).
        core.catalog.write().tools.push(synthetic_tool(
            "dispatch-unwired",
            "dispatch-unwired",
            vec![json!({ "id": "dispatch-unwired.run", "title": "未接线" })],
        ));
        let (tx4, mut rx4) = tokio::sync::mpsc::unbounded_channel();
        let dispatch_err = dispatcher
            .execute_stream(
                "inv-dispatch-err-1".to_owned(),
                "dispatch-unwired.run".to_owned(),
                Map::new(),
                EventSink::new(tx4),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(dispatch_err.code, error_codes::COMMAND_NOT_FOUND);
        assert!(!dispatch_err.retryable);
        assert!(rx4.try_recv().is_err());
    }

    #[test]
    fn map_execution_response_and_status_error_bound_and_redact_secrets() {
        let huge = "好".repeat(wire::MAX_SUMMARY_LENGTH + 500);
        let resp = CommandExecutionResponse {
            invocation_id: "inv-map-1".to_owned(),
            state: "failed".to_owned(),
            summary: huge,
            log_cursor: "c".repeat(600),
            error_code: "MPT_ERR".to_owned(),
            error_message: "Authorization: Bearer supersecret123".to_owned(),
            retryable: true,
            error_details: Some(json_to_struct(&json!({ "detail": "x".repeat(9000) }))),
        };
        let mapped = map_execution_response(&resp);
        assert_eq!(mapped.summary.chars().count(), wire::MAX_SUMMARY_LENGTH);
        assert_eq!(mapped.log_cursor.chars().count(), wire::MAX_TEXT_LENGTH);
        assert!(!mapped.error_message.contains("supersecret123"));
        assert!(mapped.error_message.contains("****"));
        assert!(mapped.retryable);
        assert_eq!(mapped.error_details.as_ref().unwrap()["truncated"], true);

        let err = map_status_error(Status::already_exists("peer_token=mysecret"));
        assert_eq!(err.code, error_codes::INVOCATION_EXISTS);
        assert!(!err.retryable);
        assert!(!err.message.contains("mysecret"));
        assert!(err.message.contains("****"));

        assert_eq!(
            map_status_error(Status::resource_exhausted("busy")).code,
            error_codes::BUSY
        );
        assert!(map_status_error(Status::unavailable("down")).retryable);
    }

    #[tokio::test]
    async fn end_to_end_gateway_http_enforces_scope_confirmation_cancellation_and_events() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        core.catalog.write().tools.push(synthetic_tool(
            "e2e-tool",
            "e2e-tool",
            vec![json!({
                "id": "e2e-tool.sensitive",
                "title": "敏感操作",
                "requiresElevation": true,
                "supportsCancellation": true
            })],
        ));

        let handle = Arc::new(GatewayHandle::new(core.gateway_root(), true));
        let vault: Arc<dyn CloudSecretStore> = MemorySecretStore::new();
        core.attach_gateway_inner(vault, &handle).await.unwrap();

        let stop_events = CancellationToken::new();
        let mut event_stream = core.events.stream(0, stop_events.clone(), |e| {
            e.source_id == wire::MODULE_ID
        });

        let started = handle
            .execute_command(
                commands::LISTENER_START,
                json!({ "address": "127.0.0.1", "port": 0 }),
            )
            .await
            .unwrap();
        assert_eq!(started["running"], true);
        let port = handle.service().await.listener_port().await;

        let created = handle
            .execute_command(
                commands::GRANT_CREATE,
                json!({
                    "deviceName": "验收手机",
                    "commandIds": ["e2e-tool.sensitive"],
                    "allowElevated": true
                }),
            )
            .await
            .unwrap();
        let grant_id = created["grantId"].as_str().unwrap().to_owned();
        let token = handle
            .service()
            .await
            .grants
            .read_token(&grant_id)
            .await
            .unwrap()
            .unwrap();

        // Missing auth -> 401.
        let (unauth_status, _) = http_call(port, "GET", wire::CATALOG_PATH, "", "").await;
        assert_eq!(unauth_status, 401);

        // Management command -> 403.
        let (mgmt_status, _) = http_call(
            port,
            "POST",
            wire::INVOCATIONS_PATH,
            &token,
            &json!({
                "invocationId": "inv-e2e-mgmt",
                "commandId": "remote-tool-gateway.grant.revoke",
                "args": {}
            })
            .to_string(),
        )
        .await;
        assert_eq!(mgmt_status, 403);

        // Sensitive command pauses for desktop confirmation -> 202 awaiting-confirmation.
        let inv_id = "inv-e2e-confirm-1";
        let (submit_status, submit_body) = http_call(
            port,
            "POST",
            wire::INVOCATIONS_PATH,
            &token,
            &json!({
                "invocationId": inv_id,
                "commandId": "e2e-tool.sensitive",
                "args": { "secretToken": "do-not-leak", "note": "hi" }
            })
            .to_string(),
        )
        .await;
        assert_eq!(submit_status, 202);
        assert_eq!(submit_body["state"], "awaiting-confirmation");

        // Claim hands raw args to desktop once.
        let claimed = handle
            .execute_command(commands::CONFIRMATION_CLAIM, json!({ "invocationId": inv_id }))
            .await
            .unwrap();
        assert_eq!(claimed["args"]["secretToken"], "do-not-leak");

        // Start a real pending command bound to the SAME invocation_id in Core::commands.
        let pending = core
            .commands
            .start(
                ExecuteCommandRequest {
                    invocation_id: inv_id.to_owned(),
                    command_id: "e2e-tool.sensitive".to_owned(),
                    args: None,
                },
                "e2e-tool".to_owned(),
                core.events.clone(),
                core.logs.clone(),
                core.shutdown.clone(),
                |_| std::future::pending(),
            )
            .unwrap();

        // Phone cancel reaches `core.commands.cancel(inv_id)` and cancels that exact task.
        let (cancel_status, cancel_body) = http_call(
            port,
            "POST",
            &format!("/mpt-control/v1/invocations/{inv_id}/cancel"),
            &token,
            "",
        )
        .await;
        assert_eq!(cancel_status, 200);
        assert_eq!(cancel_body["cancelAccepted"], true);
        assert_eq!(cancel_body["cancelState"], "cancelling");

        let core_reply = crate::commands::finish(pending).await.unwrap();
        assert_eq!(core_reply.state, "cancelled");
        assert_eq!(core_reply.error_code, "MPT_COMMAND_CANCELLED");

        let resolved = handle
            .execute_command(
                commands::CONFIRMATION_RESOLVE,
                json!({
                    "invocationId": inv_id,
                    "accepted": true,
                    "state": core_reply.state,
                    "errorCode": core_reply.error_code,
                    "errorMessage": core_reply.error_message,
                    "retryable": false
                }),
            )
            .await
            .unwrap();
        assert_eq!(resolved["state"], "cancelled");
        assert_eq!(resolved["terminal"], true);

        // Revoke removes grant and rejects subsequent requests with 401.
        handle
            .execute_command(commands::GRANT_REVOKE, json!({ "grantId": grant_id }))
            .await
            .unwrap();
        let (revoked_status, _) = http_call(port, "GET", wire::CATALOG_PATH, &token, "").await;
        assert_eq!(revoked_status, 401);

        // Confirm host events were published without leaking tokens or raw secret args.
        let mut topics = Vec::new();
        while let Ok(Some(Ok(evt))) =
            tokio::time::timeout(Duration::from_millis(50), event_stream.next()).await
        {
            let payload_text = evt
                .payload
                .as_ref()
                .map(|s| struct_to_json(s).to_string())
                .unwrap_or_default();
            assert!(!payload_text.contains(&token));
            assert!(!payload_text.contains("do-not-leak"));
            topics.push(evt.r#type);
        }
        assert!(topics.iter().any(|t| t == "remote-tool-gateway.listener.changed"));
        assert!(topics.iter().any(|t| t == "remote-tool-gateway.grants.changed"));
        assert!(topics.iter().any(|t| t == "remote-tool-gateway.confirmation.changed"));
        assert!(topics.iter().any(|t| t == "remote-tool-gateway.invocation.changed"));

        stop_events.cancel();
        handle.service().await.shutdown().await;
    }

    #[tokio::test]
    async fn detach_gateway_resets_dispatcher_fail_closed_and_stops_listener() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        let handle = mpt_remote_tool_gateway::shared_handle(&core.gateway_root());
        core.attach_gateway_inner(MemorySecretStore::new(), &handle)
            .await
            .unwrap();
        assert!(handle.service().await.ping_host(CancellationToken::new()).await);

        core.detach_gateway().await;
        assert!(!handle.service().await.ping_host(CancellationToken::new()).await);
        assert!(
            handle
                .service()
                .await
                .build_catalog(CancellationToken::new(), true)
                .await
                .is_err()
        );
    }
}
