//! Core gateway service: Tailscale-only listener lifecycle, grant-scoped catalog, authorized
//! invocation state machine, atomic desktop confirmation claims, cancellation, revocation,
//! connection codes, audit, and inspection snapshots.

use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, RwLock};
use tokio_util::sync::CancellationToken;

use crate::connection_code::{self, ControlConnection};
use crate::dispatcher::{
    CoreDispatcher, EventSink, FailClosedDispatcher, HostCancellation, HostCatalog,
    HostCommandDescriptor, HostExecutionEvent,
};
use crate::http::{ControlHttpListener, RequestHandler};
use crate::policy::{self, ConfirmationDecision, ConfirmationRequirement};
use crate::redaction::{bound_details, bound_text, redact_text, summarize_args};
use crate::store::{AuditStore, GatewayGrant, GrantStore, InvocationRecord, InvocationStore, SecretStore};
use crate::tailnet::{format_endpoint, is_loopback, local_addresses, try_parse_tailnet};
use crate::wire::{
    self, ControlInvocation, ControlInvocationResult, ControlRequest, ControlResponse,
    DEFAULT_PORT, FILE_TRANSFER_PORT, MAX_CATALOG_COMMANDS, MAX_CATALOG_TOOLS,
    MAX_COMMAND_ID_LENGTH, MAX_INVOCATION_ID_LENGTH, MAX_MESSAGE_LENGTH, MAX_REQUEST_BYTES,
    MAX_SUMMARY_LENGTH, MAX_TEXT_LENGTH, MODULE_ID, derived_error_code, error_codes, is_safe_id,
    normalize_state, states,
};

const CATALOG_CACHE_DURATION: Duration = Duration::from_secs(5);
const COMPLETION_WINDOW: Duration = Duration::from_millis(1200);
const CANCEL_GRACE: Duration = Duration::from_secs(3);
const CANCEL_DRAIN_WINDOW: Duration = Duration::from_millis(500);

/// Optional configuration for [`RemoteToolGatewayService`].
///
/// `allow_loopback_transport` is a constructor-only switch for tests; no preference, module
/// argument, manifest field, or HTTP parameter can enable it in production.
#[derive(Debug, Clone)]
pub struct RemoteToolGatewayOptions {
    pub module_id: String,
    pub device_name: String,
    pub platform: String,
    pub inspection_timeout: Duration,
    pub default_port: u16,
    pub allow_loopback_transport: bool,
    /// Optional test override for local Tailnet address discovery.
    pub local_addresses_override: Option<Vec<IpAddr>>,
}

impl Default for RemoteToolGatewayOptions {
    fn default() -> Self {
        Self {
            module_id: MODULE_ID.to_owned(),
            device_name: default_device_name(),
            platform: default_platform().to_owned(),
            inspection_timeout: Duration::from_secs(8),
            default_port: DEFAULT_PORT,
            allow_loopback_transport: false,
            local_addresses_override: None,
        }
    }
}

pub type ChangeListener = Arc<dyn Fn(&str, &Value) + Send + Sync>;

struct CachedCatalog {
    catalog: HostCatalog,
    fetched_at: Instant,
}

struct ListenerState {
    listener: Option<ControlHttpListener>,
    address: String,
    port: u16,
    message: String,
}

pub struct RemoteToolGatewayService {
    options: RemoteToolGatewayOptions,
    dispatcher: RwLock<Arc<dyn CoreDispatcher>>,
    lifetime: CancellationToken,
    /// Serializes grant updates/revocations with invocation admission and confirmation claims so
    /// no decision ever straddles a revocation or narrowed whitelist.
    admission: AsyncMutex<()>,
    catalog_cache: Mutex<Option<CachedCatalog>>,
    listener: AsyncMutex<ListenerState>,
    change_listeners: Mutex<Vec<ChangeListener>>,
    pub grants: GrantStore,
    pub invocations: InvocationStore,
    pub audit: AuditStore,
}

impl RemoteToolGatewayService {
    pub fn new(
        data_dir: &Path,
        secrets: Arc<dyn SecretStore>,
        dispatcher: Arc<dyn CoreDispatcher>,
        options: RemoteToolGatewayOptions,
    ) -> Self {
        let grants = GrantStore::new(data_dir, secrets, &options.module_id);
        let audit = AuditStore::new(data_dir);
        Self {
            options,
            dispatcher: RwLock::new(dispatcher),
            lifetime: CancellationToken::new(),
            admission: AsyncMutex::new(()),
            catalog_cache: Mutex::new(None),
            listener: AsyncMutex::new(ListenerState {
                listener: None,
                address: String::new(),
                port: 0,
                message: "监听未开启；默认不绑定任何网络地址。".to_owned(),
            }),
            change_listeners: Mutex::new(Vec::new()),
            grants,
            invocations: InvocationStore::new(),
            audit,
        }
    }

    /// Creates a service with the default fail-closed dispatcher.
    pub fn with_fail_closed(
        data_dir: &Path,
        secrets: Arc<dyn SecretStore>,
        options: RemoteToolGatewayOptions,
    ) -> Self {
        Self::new(data_dir, secrets, Arc::new(FailClosedDispatcher), options)
    }

    pub async fn initialize(&self) -> anyhow::Result<()> {
        self.grants.load().await?;
        self.audit.load().await?;
        Ok(())
    }

    pub async fn set_dispatcher(&self, dispatcher: Arc<dyn CoreDispatcher>) {
        *self.dispatcher.write().await = dispatcher;
        *self.catalog_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn subscribe_changes(&self, listener: ChangeListener) {
        self.change_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(listener);
    }

    pub fn replace_change_listeners(&self, listeners: Vec<ChangeListener>) {
        *self
            .change_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = listeners;
    }

    pub fn is_shutdown(&self) -> bool {
        self.lifetime.is_cancelled()
    }

    pub fn options(&self) -> &RemoteToolGatewayOptions {
        &self.options
    }

    pub fn available_tailnet_addresses(&self) -> Vec<IpAddr> {
        if let Some(ref ov) = self.options.local_addresses_override {
            let mut out = ov.clone();
            out.retain(|ip| crate::tailnet::is_tailnet(*ip));
            out.sort_by_key(|ip| match ip {
                IpAddr::V4(v4) => (0u8, v4.to_string()),
                IpAddr::V6(v6) => (1u8, v6.to_string()),
            });
            out.dedup();
            return out;
        }
        local_addresses()
    }

    // ---- listener lifecycle -------------------------------------------------------------------

    pub async fn listener_running(&self) -> bool {
        let guard = self.listener.lock().await;
        guard
            .listener
            .as_ref()
            .is_some_and(ControlHttpListener::is_running)
    }

    pub async fn listener_port(&self) -> u16 {
        self.listener.lock().await.port
    }

    pub async fn listener_address(&self) -> String {
        self.listener.lock().await.address.clone()
    }

    pub async fn listener_message(&self) -> String {
        self.listener.lock().await.message.clone()
    }

    /// Starts (or rebinds) the Tailnet-only HTTP listener. Conflicting binds fail without tearing
    /// down an already-working listener.
    pub async fn start_listener(
        self: &Arc<Self>,
        address: &str,
        port: u16,
    ) -> anyhow::Result<String> {
        let ip = self.resolve_bind_address(address)?;
        let ephemeral = port == 0 && self.options.allow_loopback_transport;
        if !ephemeral && port < 1024 {
            anyhow::bail!("监听端口应在 1024–65535 之间。");
        }
        if port == FILE_TRANSFER_PORT {
            anyhow::bail!("端口 {FILE_TRANSFER_PORT} 已被文件互传使用，请换一个端口。");
        }

        let mut state = self.listener.lock().await;
        let current_ip: Option<IpAddr> = state.address.parse().ok();
        if state
            .listener
            .as_ref()
            .is_some_and(ControlHttpListener::is_running)
            && current_ip == Some(ip)
            && port != 0
            && port == state.port
        {
            return Ok(format_endpoint(ip, state.port));
        }

        let svc = Arc::clone(self);
        let handler: RequestHandler = Arc::new(move |req, cancel| {
            let svc = Arc::clone(&svc);
            Box::pin(async move { svc.handle_request(req, cancel).await })
        });

        let new_listener =
            ControlHttpListener::start(ip, port, self.options.allow_loopback_transport, handler)
                .await
                .map_err(|err| {
                    let msg = redact_text(&err.to_string());
                    if state
                        .listener
                        .as_ref()
                        .is_none_or(|l| !l.is_running())
                    {
                        state.message = msg.clone();
                    }
                    anyhow::anyhow!("无法在 {} 上监听：{msg}", format_endpoint(ip, port))
                })?;

        let old = state.listener.take();
        let bound_port = new_listener.local_addr().port();
        let endpoint = format_endpoint(ip, bound_port);
        state.listener = Some(new_listener);
        state.address = ip.to_string();
        state.port = bound_port;
        state.message = format!("正在 {endpoint} 上等待已授权的手机。");
        let msg = state.message.clone();
        drop(state);

        if let Some(old_listener) = old {
            old_listener.stop().await;
        }

        self.audit.record("listener-start", "", "", "", "", "running", &msg);
        self.publish(
            "listener.changed",
            json!({ "running": true, "address": ip.to_string(), "port": bound_port }),
        );
        Ok(endpoint)
    }

    pub async fn stop_listener(&self) {
        let old = {
            let mut state = self.listener.lock().await;
            let old = state.listener.take();
            if old.is_some() {
                state.address.clear();
                state.port = 0;
                state.message = "监听已停止；不会接受任何网络请求。".to_owned();
            }
            old
        };
        if let Some(listener) = old {
            listener.stop().await;
            self.audit.record(
                "listener-stop",
                "",
                "",
                "",
                "",
                "stopped",
                "监听已停止；不会接受任何网络请求。",
            );
            self.publish("listener.changed", json!({ "running": false }));
        }
    }

    fn resolve_bind_address(&self, address: &str) -> anyhow::Result<IpAddr> {
        let trimmed = address.trim();
        if self.options.allow_loopback_transport
            && let Ok(parsed) = trimmed.parse::<IpAddr>()
            && is_loopback(parsed)
        {
            return Ok(parsed);
        }

        let ip = try_parse_tailnet(trimmed).ok_or_else(|| {
            anyhow::anyhow!(
                "监听地址必须是本机当前的 Tailscale IP（100.64.0.0/10 或 fd7a:115c:a1e0::/48）。"
            )
        })?;
        if !self.available_tailnet_addresses().contains(&ip) {
            anyhow::bail!("该地址不是本机当前的 Tailscale IP；请先连接 Tailscale 网络。");
        }
        Ok(ip)
    }

    // ---- HTTP surface -------------------------------------------------------------------------

    pub async fn handle_request(
        self: &Arc<Self>,
        request: ControlRequest,
        cancel: CancellationToken,
    ) -> ControlResponse {
        if !request.path.starts_with(wire::PREFIX) {
            return ControlResponse::error(404, error_codes::NOT_FOUND, "未知的接口。");
        }

        let Some(grant) = self.authenticate(&request).await else {
            self.audit.record(
                "auth-rejected",
                "",
                "",
                "",
                "",
                "unauthorized",
                "访问凭据无效或已撤销。",
            );
            return ControlResponse::error(
                401,
                error_codes::UNAUTHORIZED,
                "访问凭据无效或已撤销。",
            );
        };

        if request.path == wire::CATALOG_PATH {
            return if request.method == "GET" {
                self.catalog_response(&grant, cancel).await
            } else {
                method_not_allowed()
            };
        }

        if request.path == wire::INVOCATIONS_PATH {
            return if request.method == "POST" {
                self.submit_invocation(&grant, &request, cancel).await
            } else {
                method_not_allowed()
            };
        }

        if let Some((invocation_id, is_cancel)) = try_match_invocation(&request.path) {
            if is_cancel {
                return if request.method == "POST" {
                    self.cancel_invocation(&grant, &invocation_id, cancel).await
                } else {
                    method_not_allowed()
                };
            }
            return if request.method == "GET" {
                self.read_invocation(&grant, &invocation_id).await
            } else {
                method_not_allowed()
            };
        }

        if request.method != "GET" && request.method != "POST" {
            return method_not_allowed();
        }
        ControlResponse::error(404, error_codes::NOT_FOUND, "未知的接口。")
    }

    async fn authenticate(&self, request: &ControlRequest) -> Option<GatewayGrant> {
        let header = request.authorization.trim();
        let prefix = "Bearer ";
        if header.len() < prefix.len()
            || !header.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        {
            return None;
        }
        let token = header[prefix.len()..].trim();
        if token.len() < connection_code::MINIMUM_TOKEN_LENGTH {
            return None;
        }
        self.grants.find_by_token(token).await
    }

    async fn catalog_response(
        &self,
        grant: &GatewayGrant,
        cancel: CancellationToken,
    ) -> ControlResponse {
        let catalog = match self.build_catalog(cancel, false).await {
            Ok(cat) => cat,
            Err(err) => {
                return ControlResponse::error(
                    502,
                    error_codes::HOST_UNAVAILABLE,
                    &redact_text(&err.to_string()),
                );
            }
        };

        if self.grants.find(&grant.grant_id).is_none() {
            return ControlResponse::error(
                401,
                error_codes::UNAUTHORIZED,
                "该设备的授权已被撤销。",
            );
        }

        let tools: Vec<Value> = catalog
            .tools
            .iter()
            .take(MAX_CATALOG_TOOLS)
            .map(|t| {
                json!({
                    "toolId": t.tool_id,
                    "moduleId": t.module_id,
                    "title": t.title,
                    "description": t.description,
                    "category": t.category,
                    "state": t.state,
                    "availability": t.availability,
                })
            })
            .collect();

        let commands: Vec<Value> = catalog
            .commands
            .iter()
            .take(MAX_CATALOG_COMMANDS)
            .map(|c| {
                let allowed = self.is_allowed_for_grant(grant, c);
                let reason = if allowed {
                    ""
                } else {
                    self.not_allowed_reason(grant, c)
                };
                let params: Vec<Value> = c.parameters.iter().map(|p| p.to_json()).collect();
                json!({
                    "commandId": c.command_id,
                    "moduleId": c.module_id,
                    "title": c.title,
                    "subtitle": c.subtitle,
                    "dangerLevel": c.danger_level,
                    "requiresElevation": c.requires_elevation,
                    "supportsProgress": c.supports_progress,
                    "supportsCancellation": c.supports_cancellation,
                    "parameters": params,
                    "allowed": allowed,
                    "notAllowedReason": reason,
                })
            })
            .collect();

        self.grants.touch(&grant.grant_id).await;
        self.audit.record(
            "catalog",
            &grant.grant_id,
            &grant.device_name,
            "",
            "",
            "ok",
            "手机读取了工具目录。",
        );

        ControlResponse::json_value(
            200,
            &json!({
                "device": {
                    "name": self.options.device_name,
                    "platform": self.options.platform,
                },
                "tools": tools,
                "commands": commands,
            }),
        )
    }

    fn is_allowed_for_grant(&self, grant: &GatewayGrant, cmd: &HostCommandDescriptor) -> bool {
        grant.allows(&cmd.command_id)
            && !policy::is_gateway_management_command(
                &cmd.command_id,
                &cmd.module_id,
                &self.options.module_id,
            )
    }

    fn not_allowed_reason(
        &self,
        grant: &GatewayGrant,
        cmd: &HostCommandDescriptor,
    ) -> &'static str {
        if policy::is_gateway_management_command(
            &cmd.command_id,
            &cmd.module_id,
            &self.options.module_id,
        ) {
            return "网关自身的授权与管理命令不能通过网络执行。";
        }
        if !grant.allows(&cmd.command_id) {
            return "未加入这台设备的授权。";
        }
        if policy::is_elevated(cmd) && !grant.allow_elevated {
            return "这台设备的授权未允许提权。";
        }
        "当前不可执行。"
    }

    async fn submit_invocation(
        self: &Arc<Self>,
        grant: &GatewayGrant,
        request: &ControlRequest,
        cancel: CancellationToken,
    ) -> ControlResponse {
        let body_val: Value = match serde_json::from_str(&request.body) {
            Ok(v) => v,
            Err(_) => {
                return ControlResponse::error(
                    400,
                    error_codes::BAD_REQUEST,
                    "请求体不是有效的 JSON 对象。",
                );
            }
        };
        let Some(body) = body_val.as_object() else {
            return ControlResponse::error(
                400,
                error_codes::BAD_REQUEST,
                "请求体不是有效的 JSON 对象。",
            );
        };

        let invocation_id = read_str(body, "invocationId");
        let command_id = read_str(body, "commandId");
        if !is_safe_id(&invocation_id, MAX_INVOCATION_ID_LENGTH) {
            return ControlResponse::error(
                400,
                error_codes::BAD_REQUEST,
                "invocationId 必须是 1–64 位的字母、数字、点、横线或下划线。",
            );
        }
        if command_id.is_empty() || command_id.len() > MAX_COMMAND_ID_LENGTH {
            return ControlResponse::error(400, error_codes::BAD_REQUEST, "commandId 无效。");
        }
        let args: Map<String, Value> = match body.get("args") {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        if serde_json::to_string(&args).map_or(true, |s| s.len() > MAX_REQUEST_BYTES) {
            return ControlResponse::error(413, error_codes::PAYLOAD_TOO_LARGE, "参数超过大小上限。");
        }

        // Idempotent replay for the same grant & identical request; 409 otherwise.
        if let Some(existing) = self.invocations.find(&invocation_id) {
            return if existing.grant_id == grant.grant_id
                && existing.command_id == command_id
                && existing.args == args
            {
                ControlResponse::json_value(200, &existing.to_wire().to_json())
            } else {
                ControlResponse::error(
                    409,
                    error_codes::INVOCATION_EXISTS,
                    "该调用编号已被占用，请使用新的编号重试。",
                )
            };
        }

        // Slow catalog read happens outside the admission gate so other devices stay responsive.
        let catalog = match self.build_catalog(cancel.clone(), false).await {
            Ok(cat) => cat,
            Err(err) => {
                return ControlResponse::error(
                    502,
                    error_codes::HOST_UNAVAILABLE,
                    &redact_text(&err.to_string()),
                );
            }
        };

        let Some(command) = catalog.commands.iter().find(|c| c.command_id == command_id) else {
            self.audit.record(
                "invocation-rejected",
                &grant.grant_id,
                &grant.device_name,
                &command_id,
                &invocation_id,
                "not-found",
                "命令不存在。",
            );
            return ControlResponse::error(
                404,
                error_codes::COMMAND_NOT_FOUND,
                "电脑上不存在该命令，请刷新目录后重试。",
            );
        };

        if policy::is_gateway_management_command(
            &command.command_id,
            &command.module_id,
            &self.options.module_id,
        ) {
            self.audit.record(
                "invocation-rejected",
                &grant.grant_id,
                &grant.device_name,
                &command_id,
                &invocation_id,
                "forbidden",
                "网关管理命令不能远程执行。",
            );
            return ControlResponse::error(
                403,
                error_codes::FORBIDDEN,
                "网关自身的授权与管理命令不能通过网络执行。",
            );
        }

        // Re-check live grant inside admission gate so revocation/narrowing during catalog read wins.
        let record = {
            let _admission = self.admission.lock().await;
            let Some(live) = self.grants.find(&grant.grant_id) else {
                self.audit.record(
                    "invocation-rejected",
                    &grant.grant_id,
                    &grant.device_name,
                    &command_id,
                    &invocation_id,
                    "revoked",
                    "授权已在请求处理期间被撤销。",
                );
                return ControlResponse::error(
                    401,
                    error_codes::UNAUTHORIZED,
                    "该设备的授权已被撤销。",
                );
            };

            if !live.allows(&command_id) {
                self.audit.record(
                    "invocation-rejected",
                    &live.grant_id,
                    &live.device_name,
                    &command_id,
                    &invocation_id,
                    "not-authorized",
                    "该命令未加入本设备的授权。",
                );
                return ControlResponse::error(
                    403,
                    error_codes::COMMAND_NOT_AUTHORIZED,
                    "该命令未授权给这台设备；请在电脑上调整授权。",
                );
            }

            let elevated = policy::is_elevated(command);
            if elevated && !live.allow_elevated {
                self.audit.record(
                    "invocation-rejected",
                    &live.grant_id,
                    &live.device_name,
                    &command_id,
                    &invocation_id,
                    "elevation-not-allowed",
                    "授权未允许提权。",
                );
                return ControlResponse::error(
                    403,
                    error_codes::ELEVATION_NOT_ALLOWED,
                    "该命令需要管理员权限，而这台设备的授权未允许提权。",
                );
            }

            let decision = policy::evaluate(command);
            if decision.requirement == ConfirmationRequirement::Unsupported {
                self.audit.record(
                    "invocation-rejected",
                    &live.grant_id,
                    &live.device_name,
                    &command_id,
                    &invocation_id,
                    "unsupported-confirmation",
                    &decision.reason,
                );
                return ControlResponse::error(
                    409,
                    error_codes::UNSUPPORTED_CONFIRMATION,
                    &decision.reason,
                );
            }

            let summary = summarize_args(&args, 400);
            let record = Arc::new(InvocationRecord::new(
                invocation_id.clone(),
                live.grant_id.clone(),
                live.device_name.clone(),
                command_id.clone(),
                command.title.clone(),
                args,
                summary.clone(),
                elevated,
                decision.kind.clone(),
                decision.reason.clone(),
            ));

            if !self.invocations.try_add(Arc::clone(&record)) {
                return ControlResponse::error(
                    409,
                    error_codes::INVOCATION_EXISTS,
                    "该调用编号已被占用，请使用新的编号重试。",
                );
            }

            if decision.requirement == ConfirmationRequirement::Desktop {
                self.record_pending(&record, &decision);
            } else {
                self.audit.record(
                    "invocation-accepted",
                    &live.grant_id,
                    &live.device_name,
                    &command_id,
                    &invocation_id,
                    states::ACCEPTED,
                    &summary,
                );
                self.start_execution(Arc::clone(&record));
            }
            record
        };

        self.grants.touch(&grant.grant_id).await;
        let snap = record.snapshot();
        if snap.state == states::AWAITING_CONFIRMATION {
            return ControlResponse::json_value(202, &record.to_wire().to_json());
        }

        wait_for_completion(&record, COMPLETION_WINDOW, &cancel).await;
        let status = if record.snapshot().terminal { 200 } else { 202 };
        ControlResponse::json_value(status, &record.to_wire().to_json())
    }

    fn record_pending(&self, record: &InvocationRecord, decision: &ConfirmationDecision) {
        let msg = if decision.reason.is_empty() {
            "等待电脑确认。"
        } else {
            &decision.reason
        };
        record.apply(states::AWAITING_CONFIRMATION, msg, false, None);
        self.audit.record(
            "confirmation-requested",
            &record.grant_id,
            &record.device_name,
            &record.command_id,
            &record.invocation_id,
            states::AWAITING_CONFIRMATION,
            &format!("{}: {}", decision.kind, record.args_summary),
        );
        self.publish(
            "confirmation.changed",
            json!({
                "invocationId": record.invocation_id,
                "commandId": record.command_id,
                "deviceName": record.device_name,
                "kind": decision.kind,
            }),
        );
    }

    async fn read_invocation(&self, grant: &GatewayGrant, invocation_id: &str) -> ControlResponse {
        let Some(record) = self.invocations.find(invocation_id) else {
            return ControlResponse::error(404, error_codes::NOT_FOUND, "没有找到该调用。");
        };
        if record.grant_id != grant.grant_id {
            // Identical answer for unknown and foreign invocations: zero existence leak.
            return ControlResponse::error(404, error_codes::NOT_FOUND, "没有找到该调用。");
        }
        if self.grants.find(&grant.grant_id).is_none() {
            return ControlResponse::error(
                401,
                error_codes::UNAUTHORIZED,
                "该设备的授权已被撤销。",
            );
        }
        self.grants.touch(&grant.grant_id).await;
        ControlResponse::json_value(200, &record.to_wire().to_json())
    }

    async fn cancel_invocation(
        &self,
        grant: &GatewayGrant,
        invocation_id: &str,
        cancel: CancellationToken,
    ) -> ControlResponse {
        let Some(record) = self.invocations.find(invocation_id) else {
            return ControlResponse::error(404, error_codes::NOT_FOUND, "没有找到该调用。");
        };
        if record.grant_id != grant.grant_id {
            return ControlResponse::error(404, error_codes::NOT_FOUND, "没有找到该调用。");
        }
        if self.grants.find(&grant.grant_id).is_none() {
            return ControlResponse::error(
                401,
                error_codes::UNAUTHORIZED,
                "该设备的授权已被撤销。",
            );
        }
        if record.snapshot().terminal {
            return cancel_response(&record, false, "调用已经结束。", None);
        }

        // Unclaimed pending confirmations are cancelled locally; claimed ones go to the runtime.
        if record.try_cancel_pending() {
            self.audit.record(
                "confirmation-cancelled",
                &record.grant_id,
                &record.device_name,
                &record.command_id,
                &record.invocation_id,
                states::CANCELLED,
                "手机取消了待确认调用。",
            );
            self.publish(
                "confirmation.changed",
                json!({ "invocationId": record.invocation_id }),
            );
            return cancel_response(&record, true, "已取消等待电脑确认的调用。", None);
        }

        let dispatcher = self.dispatcher.read().await.clone();
        let cancellation: HostCancellation = match dispatcher
            .cancel(invocation_id.to_owned(), cancel)
            .await
        {
            Ok(c) => c,
            Err(err) => {
                return ControlResponse::error(
                    502,
                    error_codes::HOST_UNAVAILABLE,
                    &redact_text(&err.message),
                );
            }
        };

        if cancellation.accepted {
            if !record.snapshot().terminal {
                let msg = if cancellation.message.is_empty() {
                    "已向运行时请求取消，等待最终结果。"
                } else {
                    &cancellation.message
                };
                record.mark_cancel_accepted(msg);
            }
            request_graceful_stream_stop(&record);
        }

        let snapshot = record.snapshot();
        self.audit.record(
            "invocation-cancel",
            &record.grant_id,
            &record.device_name,
            &record.command_id,
            &record.invocation_id,
            if cancellation.accepted {
                "accepted"
            } else {
                "rejected"
            },
            &cancellation.message,
        );

        let reply_message = if cancellation.message.is_empty() {
            record.to_wire().message
        } else {
            cancellation.message.clone()
        };
        let cancel_state = if cancellation.state.is_empty() {
            snapshot.state
        } else {
            cancellation.state
        };
        cancel_response(&record, cancellation.accepted, &reply_message, Some(&cancel_state))
    }

    // ---- background execution -----------------------------------------------------------------

    fn start_execution(self: &Arc<Self>, record: Arc<InvocationRecord>) {
        let token = self.lifetime.child_token();
        record.set_execution_token(Some(token.clone()));
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            svc.run_execution(record, token).await;
        });
    }

    async fn run_execution(&self, record: Arc<InvocationRecord>, token: CancellationToken) {
        record.apply(states::RUNNING, "正在电脑上执行。", false, None);
        self.publish(
            "invocation.changed",
            json!({ "invocationId": record.invocation_id, "state": states::RUNNING }),
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<HostExecutionEvent>();
        let sink = EventSink::new(tx);
        let dispatcher = self.dispatcher.read().await.clone();

        let inv_id = record.invocation_id.clone();
        let cmd_id = record.command_id.clone();
        let args = record.args.clone();
        let exec_token = token.clone();
        let mut exec_fut = Box::pin(dispatcher.execute_stream(inv_id, cmd_id, args, sink, exec_token));
        let mut exec_done = false;
        let mut exec_err = None;

        let mut cancel_deadline: Option<tokio::time::Instant> = None;

        loop {
            if cancel_deadline.is_none() && token.is_cancelled() {
                // Drain events already queued, then let `exec_fut` react to cancellation for a
                // bounded window before declaring the outcome unconfirmed.
                while let Ok(evt) = rx.try_recv() {
                    if self.handle_execution_event(&record, evt) {
                        break;
                    }
                }
                if record.snapshot().terminal {
                    break;
                }
                cancel_deadline = Some(tokio::time::Instant::now() + CANCEL_DRAIN_WINDOW);
            }

            let wait_for_deadline = async {
                match cancel_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                biased;
                _ = wait_for_deadline, if cancel_deadline.is_some() => {
                    // Drain events emitted just before the drain deadline expired.
                    while let Ok(evt) = rx.try_recv() {
                        if self.handle_execution_event(&record, evt) {
                            break;
                        }
                    }
                    if !record.snapshot().terminal {
                        self.complete_without_terminal(
                            &record,
                            "调用在运行时返回最终结果前中断（网关停止或连接中断）。",
                        );
                    }
                    break;
                }
                maybe_evt = rx.recv() => {
                    match maybe_evt {
                        Some(evt) => {
                            if self.handle_execution_event(&record, evt) {
                                break;
                            }
                        }
                        None if exec_done => break,
                        None => {
                            // Sender dropped while future still finishing.
                            if let Ok(Err(err)) = tokio::time::timeout(Duration::from_millis(50), &mut exec_fut).await {
                                exec_err = Some(err);
                            }
                            break;
                        }
                    }
                }
                res = &mut exec_fut, if !exec_done => {
                    exec_done = true;
                    if let Err(err) = res {
                        exec_err = Some(err);
                    }
                    // Drain any events already queued before finishing.
                    while let Ok(evt) = rx.try_recv() {
                        if self.handle_execution_event(&record, evt) {
                            break;
                        }
                    }
                    break;
                }
                _ = token.cancelled(), if cancel_deadline.is_none() => {
                    // Loop back to drain queued events and arm the bounded cancellation window
                    // after `exec_fut` had a chance to observe `token.cancelled()`.
                }
            }
        }

        if !record.snapshot().terminal {
            if let Some(err) = exec_err {
                let msg = redact_text(&err.message);
                let code = if err.code.is_empty() {
                    error_codes::HOST_UNAVAILABLE
                } else {
                    &err.code
                };
                let res = ControlInvocationResult {
                    invocation_id: record.invocation_id.clone(),
                    state: states::FAILED.to_owned(),
                    summary: String::new(),
                    log_cursor: String::new(),
                    error_code: bound_text(code, MAX_TEXT_LENGTH),
                    error_message: bound_text(&msg, MAX_MESSAGE_LENGTH),
                    retryable: err.retryable,
                    error_details: None,
                };
                record.apply(states::FAILED, &msg, true, Some(res));
            } else {
                self.complete_without_terminal(&record, "运行时没有返回最终结果。");
            }
        }

        record.clear_execution_token();
        let final_wire = record.to_wire();
        self.audit.record(
            "invocation-finished",
            &record.grant_id,
            &record.device_name,
            &record.command_id,
            &record.invocation_id,
            &final_wire.state,
            &final_wire.message,
        );
        self.publish(
            "invocation.changed",
            json!({ "invocationId": record.invocation_id, "state": final_wire.state }),
        );
    }

    fn handle_execution_event(&self, record: &InvocationRecord, evt: HostExecutionEvent) -> bool {
        if let Some(final_res) = evt.final_response {
            self.complete_from_host(record, final_res);
            return true;
        }
        if evt.terminal {
            let norm = normalize_state(&evt.state);
            let msg = bound_text(&evt.message, MAX_MESSAGE_LENGTH);
            let res = ControlInvocationResult {
                invocation_id: record.invocation_id.clone(),
                state: norm.clone(),
                summary: bound_text(&evt.message, MAX_SUMMARY_LENGTH),
                log_cursor: String::new(),
                error_code: derived_error_code(&norm).to_owned(),
                error_message: msg.clone(),
                retryable: false,
                error_details: None,
            };
            self.complete_from_host(record, res);
            return true;
        }
        record.apply(&normalize_state(&evt.state), &evt.message, false, None);
        false
    }

    fn complete_without_terminal(&self, record: &InvocationRecord, context: &str) {
        let cancel_requested = record.snapshot().cancel_requested;
        let error_code = if cancel_requested {
            error_codes::CANCEL_UNCONFIRMED
        } else {
            error_codes::HOST_STREAM_ENDED
        };
        let message = if cancel_requested {
            format!("{context}取消请求已被运行时接受，但没有收到最终结果；这次执行的结果未知。")
        } else {
            context.to_owned()
        };
        let bounded = bound_text(&message, MAX_MESSAGE_LENGTH);
        let res = ControlInvocationResult {
            invocation_id: record.invocation_id.clone(),
            state: states::FAILED.to_owned(),
            summary: bound_text(&message, MAX_SUMMARY_LENGTH),
            log_cursor: String::new(),
            error_code: error_code.to_owned(),
            error_message: bounded.clone(),
            retryable: true,
            error_details: None,
        };
        record.apply(states::FAILED, &bounded, true, Some(res));
    }

    fn complete_from_host(&self, record: &InvocationRecord, result: ControlInvocationResult) -> bool {
        let state = normalize_state(&result.state);
        let summary = bound_text(&result.summary, MAX_SUMMARY_LENGTH);
        let error_message = bound_text(&result.error_message, MAX_MESSAGE_LENGTH);
        let display = if !summary.is_empty() {
            summary.clone()
        } else {
            error_message.clone()
        };
        let bounded = ControlInvocationResult {
            invocation_id: bound_text(&result.invocation_id, MAX_INVOCATION_ID_LENGTH),
            state: state.clone(),
            summary,
            log_cursor: bound_text(&result.log_cursor, MAX_TEXT_LENGTH),
            error_code: bound_text(&result.error_code, MAX_TEXT_LENGTH),
            error_message,
            retryable: result.retryable,
            error_details: bound_details(result.error_details),
        };
        record.apply(&state, &display, true, Some(bounded))
    }

    // ---- desktop confirmations ----------------------------------------------------------------

    /// Atomically hands a pending confirmation's raw arguments to at most one desktop caller.
    ///
    /// The catalog refresh runs outside the admission lock; live grant, whitelist, elevation,
    /// and `try_claim` all run inside the same admission boundary.
    pub async fn claim_confirmation(
        &self,
        invocation_id: &str,
        cancel: CancellationToken,
    ) -> anyhow::Result<Value> {
        let record = self
            .invocations
            .find(invocation_id)
            .ok_or_else(|| anyhow::anyhow!("没有找到该待确认调用。"))?;
        let snap = record.snapshot();
        if snap.terminal {
            anyhow::bail!("该调用已经结束。");
        }
        if snap.claimed {
            anyhow::bail!("该调用已被电脑端受理，不能重复领取。");
        }
        if snap.state != states::AWAITING_CONFIRMATION {
            anyhow::bail!("该调用已不在等待确认。");
        }

        let catalog = self.build_catalog(cancel, true).await.map_err(|err| {
            anyhow::anyhow!("当前无法读取本机工具目录，请稍后重试：{}", redact_text(&err.to_string()))
        })?;

        let Some(command) = catalog
            .commands
            .iter()
            .find(|c| c.command_id == record.command_id)
        else {
            self.fail_unclaimable(
                &record,
                error_codes::COMMAND_NOT_FOUND,
                "电脑上已不存在该命令，无法执行这次调用。",
            );
            anyhow::bail!("电脑上已不存在该命令。");
        };

        if policy::is_gateway_management_command(
            &command.command_id,
            &command.module_id,
            &self.options.module_id,
        ) {
            self.fail_unclaimable(&record, error_codes::FORBIDDEN, "网关管理命令不能执行。");
            anyhow::bail!("网关自身的授权与管理命令不能执行。");
        }

        {
            let _admission = self.admission.lock().await;
            let Some(live) = self.grants.find(&record.grant_id) else {
                self.fail_unclaimable(
                    &record,
                    error_codes::UNAUTHORIZED,
                    "该设备的授权已被撤销，无法执行这次调用。",
                );
                anyhow::bail!("该设备的授权已被撤销。");
            };

            if !live.allows(&record.command_id) {
                self.fail_unclaimable(
                    &record,
                    error_codes::COMMAND_NOT_AUTHORIZED,
                    "该命令已被移出这台设备的授权。",
                );
                anyhow::bail!("该命令已不在授权列表中。");
            }

            if policy::is_elevated(command) && !live.allow_elevated {
                self.fail_unclaimable(
                    &record,
                    error_codes::ELEVATION_NOT_ALLOWED,
                    "这台设备的授权已不再允许提权。",
                );
                anyhow::bail!("这台设备的授权不允许提权。");
            }

            let decision = policy::evaluate(command);
            if decision.requirement == ConfirmationRequirement::Unsupported {
                self.fail_unclaimable(&record, error_codes::UNSUPPORTED_CONFIRMATION, &decision.reason);
                anyhow::bail!("{}", decision.reason);
            }

            if !record.try_claim() {
                let after = record.snapshot();
                if after.terminal {
                    anyhow::bail!("该调用已经结束（{}），无法再领取。", after.state);
                }
                anyhow::bail!("该调用已被电脑端受理，不能重复领取。");
            }
        }

        self.audit.record(
            "confirmation-claimed",
            &record.grant_id,
            &record.device_name,
            &record.command_id,
            &record.invocation_id,
            states::CLAIMED,
            &record.args_summary,
        );
        self.publish(
            "confirmation.changed",
            json!({ "invocationId": record.invocation_id, "state": states::CLAIMED }),
        );

        Ok(json!({
            "invocationId": record.invocation_id,
            "commandId": record.command_id,
            "commandTitle": record.command_title,
            "grantId": record.grant_id,
            "deviceName": record.device_name,
            "requiresElevation": record.requires_elevation,
            "kind": record.confirmation_kind,
            "argsSummary": record.args_summary,
            "args": Value::Object(record.args.clone()),
        }))
    }

    fn fail_unclaimable(&self, record: &InvocationRecord, error_code: &str, message: &str) {
        record.fail_closed(message, error_code, false);
        self.audit.record(
            "confirmation-failed",
            &record.grant_id,
            &record.device_name,
            &record.command_id,
            &record.invocation_id,
            states::FAILED,
            message,
        );
        self.publish(
            "confirmation.changed",
            json!({ "invocationId": record.invocation_id, "state": states::FAILED }),
        );
    }

    /// Records the desktop user's rejection or the real runtime outcome of a claimed confirmation.
    pub fn resolve_confirmation(&self, resolution: &Map<String, Value>) -> anyhow::Result<Value> {
        let invocation_id = read_str(resolution, "invocationId");
        let record = self
            .invocations
            .find(&invocation_id)
            .ok_or_else(|| anyhow::anyhow!("没有找到该待确认调用。"))?;

        // Idempotent if already terminal.
        if record.snapshot().terminal {
            return Ok(record.to_wire().to_json());
        }

        let accepted = read_bool(resolution, "accepted");
        if !accepted {
            let mut reject_msg = bound_text(&read_str(resolution, "errorMessage"), MAX_MESSAGE_LENGTH);
            if reject_msg.is_empty() {
                reject_msg = "电脑端用户拒绝了此操作。".to_owned();
            }
            if !record.try_reject_pending(&reject_msg) {
                anyhow::bail!("该调用已被电脑端受理，只能报告真实执行结果。");
            }
            self.audit.record(
                "confirmation-resolved",
                &record.grant_id,
                &record.device_name,
                &record.command_id,
                &record.invocation_id,
                states::REJECTED,
                &reject_msg,
            );
            self.publish(
                "invocation.changed",
                json!({ "invocationId": record.invocation_id, "state": states::REJECTED }),
            );
            return Ok(record.to_wire().to_json());
        }

        if !record.snapshot().claimed {
            anyhow::bail!("必须先通过 confirmation.claim 领取待确认调用，才能报告执行结果。");
        }

        let raw_state = read_str(resolution, "state");
        let summary = bound_text(&read_str(resolution, "summary"), MAX_SUMMARY_LENGTH);
        let error_code = bound_text(&read_str(resolution, "errorCode"), MAX_TEXT_LENGTH);
        let error_message = bound_text(&read_str(resolution, "errorMessage"), MAX_MESSAGE_LENGTH);
        let retryable = read_bool(resolution, "retryable");
        let normalized = normalize_state(&raw_state);

        let applied = match normalized.as_str() {
            states::SUCCEEDED => {
                let msg = if summary.is_empty() {
                    "电脑端执行完成。".to_owned()
                } else {
                    summary.clone()
                };
                record.apply(
                    states::SUCCEEDED,
                    &msg,
                    true,
                    Some(ControlInvocationResult {
                        invocation_id: record.invocation_id.clone(),
                        state: states::SUCCEEDED.to_owned(),
                        summary: msg.clone(),
                        log_cursor: String::new(),
                        error_code: String::new(),
                        error_message: String::new(),
                        retryable: false,
                        error_details: None,
                    }),
                )
            }
            states::PERMISSION_REQUIRED => {
                let msg = if error_message.is_empty() {
                    "电脑端仍需要进一步授权（Broker/UAC）；请在电脑上完成授权后从手机重新发起。"
                        .to_owned()
                } else {
                    error_message
                };
                let code = if error_code.is_empty() {
                    "permission-required".to_owned()
                } else {
                    error_code
                };
                record.apply(
                    states::PERMISSION_REQUIRED,
                    &msg,
                    true,
                    Some(ControlInvocationResult {
                        invocation_id: record.invocation_id.clone(),
                        state: states::PERMISSION_REQUIRED.to_owned(),
                        summary: summary.clone(),
                        log_cursor: String::new(),
                        error_code: code,
                        error_message: msg.clone(),
                        retryable: true,
                        error_details: None,
                    }),
                )
            }
            states::CANCELLED => {
                let msg = if summary.is_empty() {
                    "电脑端已取消。".to_owned()
                } else {
                    summary.clone()
                };
                let code = if error_code.is_empty() {
                    "cancelled".to_owned()
                } else {
                    error_code
                };
                record.apply(
                    states::CANCELLED,
                    &msg,
                    true,
                    Some(ControlInvocationResult {
                        invocation_id: record.invocation_id.clone(),
                        state: states::CANCELLED.to_owned(),
                        summary: summary.clone(),
                        log_cursor: String::new(),
                        error_code: code,
                        error_message,
                        retryable,
                        error_details: None,
                    }),
                )
            }
            _ => {
                let msg = if !error_message.is_empty() {
                    error_message
                } else if !summary.is_empty() {
                    summary.clone()
                } else {
                    "电脑端执行失败。".to_owned()
                };
                let code = if error_code.is_empty() {
                    "command.failed".to_owned()
                } else {
                    error_code
                };
                record.apply(
                    states::FAILED,
                    &msg,
                    true,
                    Some(ControlInvocationResult {
                        invocation_id: record.invocation_id.clone(),
                        state: states::FAILED.to_owned(),
                        summary: summary.clone(),
                        log_cursor: String::new(),
                        error_code: code,
                        error_message: msg.clone(),
                        retryable,
                        error_details: None,
                    }),
                )
            }
        };

        let resolved = record.snapshot();
        if !applied {
            self.audit.record(
                "confirmation-resolve-ignored",
                &record.grant_id,
                &record.device_name,
                &record.command_id,
                &record.invocation_id,
                &resolved.state,
                "该调用已经结束，忽略后到的执行结果。",
            );
            return Ok(record.to_wire().to_json());
        }

        self.audit.record(
            "confirmation-resolved",
            &record.grant_id,
            &record.device_name,
            &record.command_id,
            &record.invocation_id,
            &resolved.state,
            &summary,
        );
        self.publish(
            "invocation.changed",
            json!({ "invocationId": record.invocation_id, "state": resolved.state }),
        );
        Ok(record.to_wire().to_json())
    }

    // ---- grants -------------------------------------------------------------------------------

    pub async fn create_grant(
        &self,
        device_name: &str,
        command_ids: &[String],
        allow_elevated: bool,
    ) -> anyhow::Result<Value> {
        let endpoint = self.ensure_listener_for_code().await?;
        let (grant, token) = self
            .grants
            .create(device_name, command_ids, allow_elevated)
            .await?;
        self.audit.record(
            "grant-created",
            &grant.grant_id,
            &grant.device_name,
            "",
            "",
            "created",
            &format!(
                "命令 {} 个；提权 {}。",
                grant.command_ids.len(),
                if grant.allow_elevated { "允许" } else { "不允许" }
            ),
        );
        self.publish("grants.changed", json!({ "grantId": grant.grant_id }));
        Ok(grant_json(&grant, &endpoint, Some(&token)))
    }

    pub async fn update_grant(
        &self,
        grant_id: &str,
        device_name: &str,
        command_ids: &[String],
        allow_elevated: bool,
    ) -> anyhow::Result<Value> {
        let updated = {
            let _admission = self.admission.lock().await;
            self.grants
                .publish_update(grant_id, device_name, command_ids, allow_elevated)?
        };
        self.grants.save().await?;
        self.audit.record(
            "grant-updated",
            &updated.grant_id,
            &updated.device_name,
            "",
            "",
            "updated",
            &format!(
                "命令 {} 个；提权 {}。",
                updated.command_ids.len(),
                if updated.allow_elevated { "允许" } else { "不允许" }
            ),
        );
        self.publish("grants.changed", json!({ "grantId": updated.grant_id }));
        let endpoint = self.current_endpoint().await;
        Ok(grant_json(&updated, &endpoint, None))
    }

    /// Immediately revokes `grant_id` inside the admission lock, then deletes its secret,
    /// persists `grants.json`, and cancels its active invocations outside the lock.
    pub async fn revoke_grant(
        &self,
        grant_id: &str,
        cancel: CancellationToken,
    ) -> anyhow::Result<Value> {
        let grant = {
            let _admission = self.admission.lock().await;
            let found = self
                .grants
                .find(grant_id)
                .ok_or_else(|| anyhow::anyhow!("未找到该设备授权。"))?;
            self.grants.mark_revoked(grant_id);
            found
        };

        self.grants.complete_revocation(grant_id).await?;

        let dispatcher = self.dispatcher.read().await.clone();
        let mut cancelled_count = 0usize;
        for record in self.invocations.active_for_grant(grant_id) {
            let snap = record.snapshot();
            if snap.state == states::AWAITING_CONFIRMATION {
                if record.try_cancel_pending() {
                    cancelled_count += 1;
                }
            } else if let Ok(cancellation) = dispatcher
                .cancel(record.invocation_id.clone(), cancel.clone())
                .await
                && cancellation.accepted
            {
                cancelled_count += 1;
                if !record.snapshot().terminal {
                    record.mark_cancel_accepted("授权已撤销，已向运行时请求取消，等待最终结果。");
                }
                request_graceful_stream_stop(&record);
            }
            self.publish(
                "invocation.changed",
                json!({ "invocationId": record.invocation_id, "state": record.snapshot().state }),
            );
        }

        self.audit.record(
            "grant-revoked",
            &grant.grant_id,
            &grant.device_name,
            "",
            "",
            "revoked",
            &format!(
                "已撤销；{cancelled_count} 个活动调用按要求取消（其余保留运行时返回的真实状态）。"
            ),
        );
        self.publish("grants.changed", json!({ "grantId": grant_id }));
        Ok(json!({
            "revoked": grant_id,
            "deviceName": grant.device_name,
            "cancelledInvocations": cancelled_count,
        }))
    }

    pub async fn get_grant_code(&self, grant_id: &str) -> anyhow::Result<Value> {
        let endpoint = self.ensure_listener_for_code().await?;
        let grant = self
            .grants
            .find(grant_id)
            .ok_or_else(|| anyhow::anyhow!("未找到该设备授权。"))?;
        let token = self
            .grants
            .read_token(grant_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("该授权缺少访问凭据，请撤销后重新创建。"))?;
        Ok(grant_json(&grant, &endpoint, Some(&token)))
    }

    async fn ensure_listener_for_code(&self) -> anyhow::Result<String> {
        let state = self.listener.lock().await;
        if !state
            .listener
            .as_ref()
            .is_some_and(ControlHttpListener::is_running)
        {
            anyhow::bail!("请先在设置中开启监听，再生成连接码。");
        }
        let ip: IpAddr = state
            .address
            .parse()
            .map_err(|_| anyhow::anyhow!("监听地址尚未就绪。"))?;
        if state.port == 0 {
            anyhow::bail!("监听地址尚未就绪。");
        }
        Ok(format_endpoint(ip, state.port))
    }

    async fn current_endpoint(&self) -> String {
        let state = self.listener.lock().await;
        if state.port > 0
            && let Ok(ip) = state.address.parse::<IpAddr>()
        {
            format_endpoint(ip, state.port)
        } else {
            String::new()
        }
    }

    // ---- catalog / inspect --------------------------------------------------------------------

    pub async fn build_catalog(
        &self,
        cancel: CancellationToken,
        force: bool,
    ) -> anyhow::Result<HostCatalog> {
        if !force {
            let guard = self.catalog_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.as_ref()
                && cached.fetched_at.elapsed() < CATALOG_CACHE_DURATION
            {
                return Ok(cached.catalog.clone());
            }
        }

        let dispatcher = self.dispatcher.read().await.clone();
        let probe = self.lifetime.child_token();
        let linked = cancel.clone();
        let timeout = self.options.inspection_timeout;

        let catalog = tokio::select! {
            _ = linked.cancelled() => anyhow::bail!("工具目录读取已取消。"),
            _ = probe.cancelled() => anyhow::bail!("网关已停止。"),
            res = tokio::time::timeout(timeout, dispatcher.get_catalog(probe.clone())) => {
                match res {
                    Ok(Ok(cat)) => cat,
                    Ok(Err(err)) => anyhow::bail!("无法读取本机运行时的工具目录：{}", redact_text(&err.message)),
                    Err(_) => {
                        probe.cancel();
                        anyhow::bail!("工具目录读取超时。");
                    }
                }
            }
        };

        *self.catalog_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedCatalog {
            catalog: catalog.clone(),
            fetched_at: Instant::now(),
        });
        Ok(catalog)
    }

    pub async fn ping_host(&self, cancel: CancellationToken) -> bool {
        let dispatcher = self.dispatcher.read().await.clone();
        let probe = self.lifetime.child_token();
        tokio::select! {
            _ = cancel.cancelled() => false,
            _ = probe.cancelled() => false,
            res = tokio::time::timeout(self.options.inspection_timeout, dispatcher.ping(probe.clone())) => {
                res.unwrap_or(false)
            }
        }
    }

    /// Safe redacted snapshot for desktop UI (`remote-tool-gateway.inspect`).
    /// Never contains tokens or raw invocation arguments.
    pub async fn describe(
        &self,
        listener_enabled: bool,
        include_catalog: bool,
        cancel: CancellationToken,
    ) -> Value {
        let grants: Vec<Value> = self
            .grants
            .grants()
            .into_iter()
            .map(|g| {
                let active = self.invocations.active_for_grant(&g.grant_id).len();
                json!({
                    "grantId": g.grant_id,
                    "deviceName": g.device_name,
                    "allowElevated": g.allow_elevated,
                    "commandIds": g.command_ids,
                    "createdAt": g.created_at,
                    "lastUsedAt": g.last_used_at,
                    "activeInvocations": active,
                })
            })
            .collect();

        let pending: Vec<Value> = self
            .invocations
            .pending_confirmations()
            .into_iter()
            .map(|r| {
                json!({
                    "invocationId": r.invocation_id,
                    "grantId": r.grant_id,
                    "deviceName": r.device_name,
                    "commandId": r.command_id,
                    "commandTitle": r.command_title,
                    "kind": r.confirmation_kind,
                    "reason": r.confirmation_reason,
                    "requiresElevation": r.requires_elevation,
                    "argsSummary": r.args_summary,
                    "claimed": r.snapshot().claimed,
                    "createdAt": r.created_at,
                })
            })
            .collect();

        let invocations: Vec<Value> = self
            .invocations
            .recent(30)
            .into_iter()
            .map(|r| {
                let w = r.to_wire();
                json!({
                    "invocationId": r.invocation_id,
                    "grantId": r.grant_id,
                    "deviceName": r.device_name,
                    "commandId": r.command_id,
                    "state": w.state,
                    "message": w.message,
                    "terminal": w.terminal,
                    "requiresElevation": r.requires_elevation,
                    "createdAt": r.created_at,
                    "updatedAt": r.updated_at(),
                    "result": w.result.to_describe_json(),
                })
            })
            .collect();

        let audit: Vec<Value> = self
            .audit
            .recent(50)
            .into_iter()
            .map(|e| {
                json!({
                    "time": e.time,
                    "kind": e.kind,
                    "grantId": e.grant_id,
                    "deviceName": e.device_name,
                    "commandId": e.command_id,
                    "invocationId": e.invocation_id,
                    "state": e.state,
                    "message": e.message,
                })
            })
            .collect();

        let (running, address, port, endpoint, message) = {
            let state = self.listener.lock().await;
            let running = state
                .listener
                .as_ref()
                .is_some_and(ControlHttpListener::is_running);
            let ep = if running
                && let Ok(ip) = state.address.parse::<IpAddr>()
            {
                format_endpoint(ip, state.port)
            } else {
                String::new()
            };
            (
                running,
                state.address.clone(),
                state.port,
                ep,
                state.message.clone(),
            )
        };

        let available: Vec<String> = self
            .available_tailnet_addresses()
            .into_iter()
            .map(|ip| ip.to_string())
            .collect();

        let mut payload = json!({
            "device": {
                "name": self.options.device_name,
                "platform": self.options.platform,
            },
            "listener": {
                "enabled": listener_enabled,
                "running": running,
                "address": address,
                "port": port,
                "endpoint": endpoint,
                "message": message,
                "availableAddresses": available,
            },
            "grants": grants,
            "pending": pending,
            "invocations": invocations,
            "audit": audit,
            "defaultPort": self.options.default_port,
        });

        if include_catalog {
            match self.build_catalog(cancel, false).await {
                Ok(catalog) => {
                    let tools: Vec<Value> = catalog
                        .tools
                        .iter()
                        .take(MAX_CATALOG_TOOLS)
                        .map(|t| {
                            json!({
                                "toolId": t.tool_id,
                                "moduleId": t.module_id,
                                "title": t.title,
                                "category": t.category,
                                "state": t.state,
                            })
                        })
                        .collect();
                    let commands: Vec<Value> = catalog
                        .commands
                        .iter()
                        .take(MAX_CATALOG_COMMANDS)
                        .map(|c| {
                            json!({
                                "commandId": c.command_id,
                                "moduleId": c.module_id,
                                "title": c.title,
                                "subtitle": c.subtitle,
                                "dangerLevel": c.danger_level,
                                "requiresElevation": c.requires_elevation,
                                "manageOnly": policy::is_gateway_management_command(
                                    &c.command_id,
                                    &c.module_id,
                                    &self.options.module_id,
                                ),
                            })
                        })
                        .collect();
                    payload["catalog"] = json!({
                        "tools": tools,
                        "commands": commands,
                    });
                }
                Err(err) => {
                    payload["catalogError"] = Value::String(redact_text(&err.to_string()));
                }
            }
        }

        payload
    }

    pub async fn shutdown(&self) {
        self.lifetime.cancel();
        self.stop_listener().await;
        for record in self.invocations.all_active() {
            if let Some(tok) = record.execution_token() {
                tok.cancel();
            }
        }
        self.audit.flush().await;
        *self.catalog_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn publish(&self, event_type: &str, payload: Value) {
        let listeners = self
            .change_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            listener(event_type, &payload);
        }
    }
}

// ---- helpers -----------------------------------------------------------------------------------

pub fn try_match_invocation(path: &str) -> Option<(String, bool)> {
    let prefix = format!("{}/", wire::INVOCATIONS_PATH);
    let rest = path.strip_prefix(&prefix)?;
    let (id, cancel) = if let Some(prefix_id) = rest.strip_suffix("/cancel") {
        (prefix_id, true)
    } else {
        (rest, false)
    };
    if id.is_empty() || id.len() > MAX_INVOCATION_ID_LENGTH || id.contains('/') {
        return None;
    }
    if !is_safe_id(id, MAX_INVOCATION_ID_LENGTH) {
        return None;
    }
    Some((id.to_owned(), cancel))
}

fn cancel_response(
    record: &InvocationRecord,
    accepted: bool,
    message: &str,
    runtime_state: Option<&str>,
) -> ControlResponse {
    let mut payload = record.to_wire().to_json();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("accepted".to_owned(), Value::Bool(accepted));
        obj.insert("cancelAccepted".to_owned(), Value::Bool(accepted));
        if !message.is_empty() {
            obj.insert(
                "message".to_owned(),
                Value::String(bound_text(message, MAX_MESSAGE_LENGTH)),
            );
        }
        if let Some(rs) = runtime_state
            && !rs.is_empty()
        {
            obj.insert(
                "cancelState".to_owned(),
                Value::String(bound_text(rs, MAX_TEXT_LENGTH)),
            );
        }
    }
    ControlResponse::json_value(200, &payload)
}

fn grant_json(grant: &GatewayGrant, endpoint: &str, token: Option<&str>) -> Value {
    let mut doc = json!({
        "grantId": grant.grant_id,
        "deviceName": grant.device_name,
        "allowElevated": grant.allow_elevated,
        "commandIds": grant.command_ids,
        "createdAt": grant.created_at,
        "lastUsedAt": grant.last_used_at,
        "endpoint": endpoint,
    });
    if let Some(tok) = token {
        let code = connection_code::encode(&ControlConnection {
            version: connection_code::CURRENT_VERSION,
            endpoint: endpoint.to_owned(),
            grant_id: grant.grant_id.clone(),
            device_name: grant.device_name.clone(),
            token: tok.to_owned(),
        });
        doc["code"] = Value::String(code);
    }
    doc
}

fn request_graceful_stream_stop(record: &InvocationRecord) {
    if let Some(token) = record.execution_token() {
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(CANCEL_GRACE) => token.cancel(),
                _ = token.cancelled() => {}
            }
        });
    }
}

async fn wait_for_completion(
    record: &InvocationRecord,
    window: Duration,
    cancel: &CancellationToken,
) {
    let deadline = Instant::now() + window;
    while !record.snapshot().terminal && Instant::now() < deadline {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
}

fn method_not_allowed() -> ControlResponse {
    ControlResponse::error(
        405,
        error_codes::METHOD_NOT_ALLOWED,
        "该接口不支持此请求方法。",
    )
}

fn read_str(obj: &Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn read_bool(obj: &Map<String, Value>, key: &str) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        _ => false,
    }
}

fn default_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "linux"
    }
}

fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "电脑".to_owned())
}

pub fn wire_invocation_json(inv: &ControlInvocation) -> Value {
    inv.to_json()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::dispatcher::{BoxFuture, GatewayError};
    use crate::store::InMemorySecretStore;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    enum ExecMode {
        ImmediateCancelled(CancellationToken),
        AsyncCancelled(CancellationToken, Duration),
        NoTerminalOnCancel(CancellationToken),
        IgnoreCancel(CancellationToken),
    }

    struct StubDispatcher {
        mode: ExecMode,
    }

    impl CoreDispatcher for StubDispatcher {
        fn get_catalog(
            &self,
            _cancel: CancellationToken,
        ) -> BoxFuture<'static, Result<HostCatalog, GatewayError>> {
            Box::pin(async { Ok(HostCatalog::default()) })
        }

        fn execute_stream(
            &self,
            invocation_id: String,
            command_id: String,
            _args: Map<String, Value>,
            events: EventSink,
            cancel: CancellationToken,
        ) -> BoxFuture<'static, Result<(), GatewayError>> {
            match &self.mode {
                ExecMode::ImmediateCancelled(started) => {
                    let started = started.clone();
                    Box::pin(async move {
                        events.emit(HostExecutionEvent {
                            invocation_id: invocation_id.clone(),
                            command_id: command_id.clone(),
                            state: states::RUNNING.to_owned(),
                            message: "运行中".to_owned(),
                            terminal: false,
                            final_response: None,
                        });
                        started.cancel();
                        cancel.cancelled().await;
                        events.emit(HostExecutionEvent {
                            invocation_id: invocation_id.clone(),
                            command_id,
                            state: states::CANCELLED.to_owned(),
                            message: "调用已取消。".to_owned(),
                            terminal: true,
                            final_response: Some(ControlInvocationResult {
                                invocation_id,
                                state: states::CANCELLED.to_owned(),
                                summary: String::new(),
                                log_cursor: String::new(),
                                error_code: "cancelled".to_owned(),
                                error_message: "调用已取消。".to_owned(),
                                retryable: true,
                                error_details: None,
                            }),
                        });
                        Ok(())
                    })
                }
                ExecMode::AsyncCancelled(started, delay) => {
                    let started = started.clone();
                    let delay = *delay;
                    Box::pin(async move {
                        events.emit(HostExecutionEvent {
                            invocation_id: invocation_id.clone(),
                            command_id: command_id.clone(),
                            state: states::RUNNING.to_owned(),
                            message: "运行中".to_owned(),
                            terminal: false,
                            final_response: None,
                        });
                        started.cancel();
                        cancel.cancelled().await;
                        tokio::time::sleep(delay).await;
                        events.emit(HostExecutionEvent {
                            invocation_id: invocation_id.clone(),
                            command_id,
                            state: states::CANCELLED.to_owned(),
                            message: "调用已取消。".to_owned(),
                            terminal: true,
                            final_response: Some(ControlInvocationResult {
                                invocation_id,
                                state: states::CANCELLED.to_owned(),
                                summary: String::new(),
                                log_cursor: String::new(),
                                error_code: "cancelled".to_owned(),
                                error_message: "调用已取消。".to_owned(),
                                retryable: true,
                                error_details: None,
                            }),
                        });
                        Ok(())
                    })
                }
                ExecMode::NoTerminalOnCancel(started) => {
                    let started = started.clone();
                    Box::pin(async move {
                        events.emit(HostExecutionEvent {
                            invocation_id,
                            command_id,
                            state: states::RUNNING.to_owned(),
                            message: "运行中".to_owned(),
                            terminal: false,
                            final_response: None,
                        });
                        started.cancel();
                        cancel.cancelled().await;
                        Ok(())
                    })
                }
                ExecMode::IgnoreCancel(started) => {
                    let started = started.clone();
                    Box::pin(async move {
                        events.emit(HostExecutionEvent {
                            invocation_id,
                            command_id,
                            state: states::RUNNING.to_owned(),
                            message: "运行中".to_owned(),
                            terminal: false,
                            final_response: None,
                        });
                        started.cancel();
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        Ok(())
                    })
                }
            }
        }

        fn cancel(
            &self,
            invocation_id: String,
            _cancel: CancellationToken,
        ) -> BoxFuture<'static, Result<HostCancellation, GatewayError>> {
            Box::pin(async move {
                Ok(HostCancellation {
                    accepted: true,
                    invocation_id,
                    state: states::CANCELLING.to_owned(),
                    message: "运行时已接受取消。".to_owned(),
                })
            })
        }

        fn ping(&self, _cancel: CancellationToken) -> BoxFuture<'static, bool> {
            Box::pin(async { true })
        }
    }

    fn make_record(id: &str) -> Arc<InvocationRecord> {
        Arc::new(InvocationRecord::new(
            id.to_owned(),
            "g-test".to_owned(),
            "手机".to_owned(),
            "demo.long".to_owned(),
            "长任务".to_owned(),
            Map::new(),
            String::new(),
            false,
            String::new(),
            String::new(),
        ))
    }

    fn make_service(dispatcher: Arc<dyn CoreDispatcher>) -> (std::path::PathBuf, Arc<RemoteToolGatewayService>) {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mpt-rtg-cancel-race-{}-{}",
            std::process::id(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test temp dir");
        let service = Arc::new(RemoteToolGatewayService::new(
            &dir,
            Arc::new(InMemorySecretStore::new()),
            dispatcher,
            RemoteToolGatewayOptions::default(),
        ));
        (dir, service)
    }

    #[tokio::test]
    async fn cancellation_lets_sync_and_async_handlers_emit_cancelled() {
        for i in 0..50 {
            let started = CancellationToken::new();
            let (dir, service) = make_service(Arc::new(StubDispatcher {
                mode: ExecMode::ImmediateCancelled(started.clone()),
            }));
            let record = make_record(&format!("inv-sync-cancel-{i}"));
            let token = CancellationToken::new();
            record.set_execution_token(Some(token.clone()));

            let cancel_token = token.clone();
            let cancel_record = Arc::clone(&record);
            let cancel_task = tokio::spawn(async move {
                started.cancelled().await;
                cancel_record.mark_cancel_accepted("运行时已接受取消。");
                cancel_token.cancel();
            });

            service.run_execution(Arc::clone(&record), token).await;
            cancel_task.await.expect("cancel task");
            assert_eq!(record.to_wire().state, states::CANCELLED, "iteration {i}");
            service.audit.flush().await;
            let _ = std::fs::remove_dir_all(&dir);
        }

        let started = CancellationToken::new();
        let (dir, service) = make_service(Arc::new(StubDispatcher {
            mode: ExecMode::AsyncCancelled(started.clone(), Duration::from_millis(20)),
        }));
        let record = make_record("inv-async-cancel");
        let token = CancellationToken::new();
        record.set_execution_token(Some(token.clone()));

        let cancel_token = token.clone();
        let cancel_record = Arc::clone(&record);
        let cancel_task = tokio::spawn(async move {
            started.cancelled().await;
            cancel_record.mark_cancel_accepted("运行时已接受取消。");
            cancel_token.cancel();
        });

        service.run_execution(Arc::clone(&record), token).await;
        cancel_task.await.expect("cancel task");
        assert_eq!(record.to_wire().state, states::CANCELLED);
        service.audit.flush().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancellation_without_terminal_or_with_hung_handler_fails_cancel_unconfirmed() {
        let started = CancellationToken::new();
        let (dir, service) = make_service(Arc::new(StubDispatcher {
            mode: ExecMode::NoTerminalOnCancel(started.clone()),
        }));
        let record = make_record("inv-no-term");
        let token = CancellationToken::new();
        record.set_execution_token(Some(token.clone()));

        let cancel_token = token.clone();
        let cancel_record = Arc::clone(&record);
        let cancel_task = tokio::spawn(async move {
            started.cancelled().await;
            cancel_record.mark_cancel_accepted("运行时已接受取消。");
            cancel_token.cancel();
        });

        service.run_execution(Arc::clone(&record), token).await;
        cancel_task.await.expect("cancel task");
        let wire = record.to_wire();
        assert_eq!(wire.state, states::FAILED);
        assert_eq!(wire.result.error_code, error_codes::CANCEL_UNCONFIRMED);
        service.audit.flush().await;
        let _ = std::fs::remove_dir_all(&dir);

        let started = CancellationToken::new();
        let (dir, service) = make_service(Arc::new(StubDispatcher {
            mode: ExecMode::IgnoreCancel(started.clone()),
        }));
        let record = make_record("inv-ignore-cancel");
        let token = CancellationToken::new();
        record.set_execution_token(Some(token.clone()));

        let cancel_token = token.clone();
        let cancel_record = Arc::clone(&record);
        let cancel_task = tokio::spawn(async move {
            started.cancelled().await;
            cancel_record.mark_cancel_accepted("运行时已接受取消。");
            cancel_token.cancel();
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            service.run_execution(Arc::clone(&record), token),
        )
        .await
        .expect("hung handler must stop after bounded cancel drain");
        cancel_task.await.expect("cancel task");
        let wire = record.to_wire();
        assert_eq!(wire.state, states::FAILED);
        assert_eq!(wire.result.error_code, error_codes::CANCEL_UNCONFIRMED);
        service.audit.flush().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
