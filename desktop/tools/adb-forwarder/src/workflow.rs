//! Bounded ADB forwarding workflow (preflight, run, retry, cancel, cleanup).
//! Portproxy mutations NEVER invoke elevated commands directly; they emit a persisted
//! one-shot broker approval request under `<root>/broker-requests/`.

use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::broker::{
    ACTION_ENSURE, ACTION_ID_APPLY, ACTION_ID_REMOVE, ACTION_REMOVE, BrokerExecutionOutcome,
    BrokerLaunchResolver, BrokerLauncher, InstalledBrokerLaunchResolver, SystemBrokerLauncher,
    approve_broker_request,
};
use crate::config::{
    PersistedWorkflowState, ToolPaths, clear_workflow_state, create_broker_request_for_broker,
    load_workflow_state, save_workflow_state,
};
use crate::model::{
    AdbDevice, ERR_COMMAND_CANCELLED, PortProxyRuleSnapshot, compact_first_line, has_adb_forward,
    has_adb_forward_conflict, has_portproxy_conflict, has_portproxy_rule, is_network_serial,
    network_port, parse_adb_devices_detailed, parse_portproxy_output,
};
use crate::process::{
    Clock, LongRunningRequest, OwnedProcess, ProcessRequest, ProcessResult, ProcessRunner,
    TcpProber, is_ssh_tunnel_executable, read_portproxy_readonly, resolve_ssh_executable,
    resolve_ssh_path,
};
use crate::redact::{display_device_id, display_text, redact_sensitive};

const MAX_CONNECT_ATTEMPTS: usize = 4;
const DEFAULT_REMOTE_HOST: &str = "r743";
const DEFAULT_REMOTE_ADB_PATH: &str = "/android/aosp/out/soong/host/linux-x86/bin/adb";

const REMOTE_AOSP_SCRIPT: &str = "\
set -euo pipefail\n\
ADB=\"$1\"\n\
ENDPOINT=\"127.0.0.1:$2\"\n\
\"$ADB\" kill-server\n\
\"$ADB\" connect \"$ENDPOINT\"\n\
STATE=\"$(\"$ADB\" devices | awk -v endpoint=\"$ENDPOINT\" '$1 == endpoint { print $2 }')\"\n\
test \"$STATE\" = \"device\"\n\
\"$ADB\" -s \"$ENDPOINT\" remount\n\
\"$ADB\" devices -l\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionMode {
    #[default]
    Wired,
    Wireless,
}

impl ConnectionMode {
    pub fn label(self) -> &'static str {
        match self {
            ConnectionMode::Wired => "USB 有线",
            ConnectionMode::Wireless => "Wi-Fi 无线",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbForwardRequest {
    pub device_serial: String,
    #[serde(default = "default_local_port")]
    pub local_forward_port: u16,
    #[serde(default = "default_shared_port")]
    pub shared_port: u16,
    #[serde(default = "default_device_port")]
    pub device_port: u16,
    #[serde(default)]
    pub include_ssh: bool,
    #[serde(default = "default_remote_host")]
    pub remote_host: String,
    #[serde(default = "default_remote_adb_path")]
    pub remote_adb_path: String,
    #[serde(default)]
    pub connection_mode: ConnectionMode,
}

fn default_local_port() -> u16 {
    15_556
}
fn default_shared_port() -> u16 {
    15_557
}
fn default_device_port() -> u16 {
    5_555
}
fn default_remote_host() -> String {
    DEFAULT_REMOTE_HOST.to_string()
}
fn default_remote_adb_path() -> String {
    DEFAULT_REMOTE_ADB_PATH.to_string()
}

impl AdbForwardRequest {
    pub fn validate(&self) -> Result<()> {
        if self.device_serial.trim().is_empty()
            || self.device_serial.chars().any(char::is_control)
        {
            bail!("请选择有效的 ADB 设备。");
        }
        let is_net = is_network_serial(&self.device_serial);
        if self.connection_mode == ConnectionMode::Wired && is_net {
            bail!("有线设备转发需要选择 USB ADB 序列号。");
        }
        if self.connection_mode == ConnectionMode::Wireless && !is_net {
            bail!("无线设备转发需要选择已连接的 host:port ADB 设备。");
        }
        for (port, name) in [
            (self.local_forward_port, "本机直连端口"),
            (self.shared_port, "Windows 共享端口"),
            (self.device_port, "设备 ADB 端口"),
        ] {
            if port == 0 {
                bail!("{name}需要在 1 到 65535 之间。");
            }
        }
        if self.local_forward_port == self.shared_port {
            bail!("本机直连端口与 Windows 共享端口需要不同。");
        }
        if self.include_ssh {
            if self.remote_host.starts_with('-') || !is_safe_remote_host(&self.remote_host) {
                bail!("远端主机只能包含字母、数字、点、下划线与连字符。");
            }
            if !is_safe_remote_adb_path(&self.remote_adb_path) {
                bail!("远端 ADB 路径需要使用只含安全字符的绝对 POSIX 路径。");
            }
        }
        Ok(())
    }

    pub fn same_target(&self, other: &Self) -> bool {
        self.device_serial == other.device_serial
            && self.local_forward_port == other.local_forward_port
            && self.shared_port == other.shared_port
            && self.device_port == other.device_port
            && self.include_ssh == other.include_ssh
            && self.connection_mode == other.connection_mode
            && self.remote_host.eq_ignore_ascii_case(&other.remote_host)
            && self.remote_adb_path == other.remote_adb_path
    }

    fn portproxy_rule(&self) -> PortProxyRuleSnapshot {
        PortProxyRuleSnapshot {
            listen_address: "0.0.0.0".to_string(),
            listen_port: self.shared_port,
            connect_address: "127.0.0.1".to_string(),
            connect_port: self.local_forward_port,
        }
    }
}

fn is_safe_remote_host(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_safe_remote_adb_path(value: &str) -> bool {
    value.starts_with('/')
        && value.len() > 1
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreflightState {
    Passed,
    Warning,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightCheck {
    pub id: String,
    pub title: String,
    pub state: PreflightState,
    pub detail: String,
    pub is_blocking: bool,
}

impl PreflightCheck {
    fn new(id: &str, title: &str, state: PreflightState, detail: String) -> Self {
        Self {
            id: id.to_string(),
            title: title.to_string(),
            state,
            detail,
            is_blocking: state == PreflightState::Failed,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightResult {
    pub can_run: bool,
    pub checks: Vec<PreflightCheck>,
    pub devices: Vec<AdbDevice>,
    pub device_tcp_port: String,
    pub adb_forward_present: bool,
    pub adb_forward_conflict: bool,
    pub port_proxy_present: bool,
    pub port_proxy_conflict: bool,
    pub local_endpoint_connected: bool,
    pub shared_endpoint_connected: bool,
    pub ssh_forward_available: bool,
    pub ssh_reachable: bool,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StepState {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
    ApprovalRequired,
    Canceled,
    Cleaned,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStep {
    pub id: String,
    pub title: String,
    pub state: StepState,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowLog {
    pub time: String,
    pub step_id: String,
    pub step_title: String,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CleanupState {
    pub device_tcp_changed: bool,
    pub original_device_tcp_port: String,
    pub adb_forward_owned: bool,
    pub port_proxy_requested: bool,
    pub port_proxy_owned: bool,
    pub tunnel_started: bool,
    pub tunnel_process_ids: Vec<u32>,
    pub connected_endpoints: Vec<String>,
    #[serde(default)]
    pub tunnel_ownership: Vec<OwnedProcess>,
    #[serde(default)]
    pub pending_broker_token: Option<String>,
    #[serde(default)]
    pub pending_broker_digest: Option<String>,
    #[serde(default)]
    pub pending_broker_path: Option<String>,
    #[serde(default)]
    pub pending_broker_sha256: Option<String>,
    #[serde(default)]
    pub pending_broker_action: Option<String>,
    #[serde(default)]
    pub pending_broker_rules: Vec<PortProxyRuleSnapshot>,
}

impl CleanupState {
    pub fn has_work(&self) -> bool {
        self.device_tcp_changed
            || self.adb_forward_owned
            || self.port_proxy_requested
            || self.port_proxy_owned
            || self.tunnel_started
            || !self.tunnel_process_ids.is_empty()
            || !self.tunnel_ownership.is_empty()
            || !self.connected_endpoints.is_empty()
            || self.pending_broker_token.is_some()
    }

    pub fn clear_pending_broker(&mut self) {
        self.pending_broker_token = None;
        self.pending_broker_digest = None;
        self.pending_broker_path = None;
        self.pending_broker_sha256 = None;
        self.pending_broker_action = None;
        self.pending_broker_rules.clear();
    }

    fn record_pending_broker(&mut self, rec: &crate::config::BrokerApprovalRequestRecord) {
        self.pending_broker_token = Some(rec.token.clone());
        self.pending_broker_digest = Some(rec.digest.clone());
        self.pending_broker_path = Some(rec.broker_path.clone());
        self.pending_broker_sha256 = Some(rec.broker_sha256.clone());
        self.pending_broker_action = Some(rec.action.clone());
        self.pending_broker_rules = rec.rules.clone();
    }

    fn matches_pending_broker(&self, action: &str, rule: &PortProxyRuleSnapshot) -> bool {
        self.pending_broker_token.is_some()
            && self
                .pending_broker_action
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(action))
            && self.pending_broker_rules.len() == 1
            && same_portproxy_rule(&self.pending_broker_rules[0], rule)
    }

    fn add_connected_endpoint(&mut self, endpoint: &str) {
        if !self
            .connected_endpoints
            .iter()
            .any(|e| e.eq_ignore_ascii_case(endpoint))
        {
            self.connected_endpoints.push(endpoint.to_string());
        }
    }
}

fn same_portproxy_rule(a: &PortProxyRuleSnapshot, b: &PortProxyRuleSnapshot) -> bool {
    crate::broker::normalize_ip_or_host(&a.listen_address)
        == crate::broker::normalize_ip_or_host(&b.listen_address)
        && a.listen_port == b.listen_port
        && crate::broker::normalize_ip_or_host(&a.connect_address)
            == crate::broker::normalize_ip_or_host(&b.connect_address)
        && a.connect_port == b.connect_port
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowResult {
    pub success: bool,
    pub canceled: bool,
    pub approval_required: bool,
    pub message: String,
    pub steps: Vec<WorkflowStep>,
    pub logs: Vec<WorkflowLog>,
    pub cleanup_state: CleanupState,
    pub broker_request: Option<Value>,
}

pub struct WorkflowEnv<'a> {
    pub paths: &'a ToolPaths,
    pub adb_path: &'a str,
    pub ssh_path: &'a str,
    pub ssh_forward_path: &'a str,
    pub is_windows: bool,
    pub runner: &'a dyn ProcessRunner,
    pub tcp: &'a dyn TcpProber,
    pub clock: &'a dyn Clock,
    pub state_key: Option<&'a [u8; 32]>,
}

/// Host-supplied `mpt-broker` integration hooks for workflow operations.
pub struct BrokerRuntime<'a> {
    pub launch_resolver: &'a dyn BrokerLaunchResolver,
    pub launcher: &'a dyn BrokerLauncher,
}

impl BrokerRuntime<'static> {
    pub fn default_readonly() -> Self {
        static RESOLVER: InstalledBrokerLaunchResolver = InstalledBrokerLaunchResolver;
        static LAUNCHER: SystemBrokerLauncher = SystemBrokerLauncher;
        Self {
            launch_resolver: &RESOLVER,
            launcher: &LAUNCHER,
        }
    }
}

pub fn pending_forward_steps(mode: ConnectionMode) -> Vec<WorkflowStep> {
    let entries = [
        ("preflight", "检查设备与工具"),
        ("portproxy", "准备 Windows 共享端口"),
        ("tunnel-cleanup", "清理旧 SSH 隧道"),
        (
            "device-ready",
            if mode == ConnectionMode::Wireless {
                "检查无线 ADB 设备"
            } else {
                "等待 USB ADB 设备"
            },
        ),
        (
            "device-tcp",
            if mode == ConnectionMode::Wireless {
                "保留无线设备网络配置"
            } else {
                "启用设备 ADB over TCP"
            },
        ),
        ("adb-forward", "创建主机 ADB 转发"),
        ("connect-local", "连接本机直连端点"),
        ("connect-shared", "连接 Windows 共享端点"),
        ("verify-local", "验证本机连接"),
        ("ssh-tunnel", "创建 SSH 反向隧道"),
        ("remote-aosp", "连接并 remount 远端 AOSP"),
        ("complete", "完成转发"),
    ];
    entries
        .into_iter()
        .map(|(id, title)| WorkflowStep {
            id: id.to_string(),
            title: title.to_string(),
            state: StepState::Pending,
            detail: "等待执行".to_string(),
        })
        .collect()
}

pub fn pending_cleanup_steps() -> Vec<WorkflowStep> {
    let entries = [
        ("cleanup-tunnel", "停止 SSH 隧道"),
        ("cleanup-connections", "断开本机 ADB 端点"),
        ("cleanup-forward", "移除主机 ADB 转发"),
        ("cleanup-device", "恢复设备 ADB 模式"),
        ("cleanup-portproxy", "移除工作流共享规则"),
    ];
    entries
        .into_iter()
        .map(|(id, title)| WorkflowStep {
            id: id.to_string(),
            title: title.to_string(),
            state: StepState::Pending,
            detail: "等待执行".to_string(),
        })
        .collect()
}

pub fn load_persisted_workflow(
    paths: &ToolPaths,
    state_key: Option<&[u8; 32]>,
) -> Option<PersistedWorkflowState> {
    load_workflow_state(&paths.workflow_state_path, state_key)
}

fn persist_session(
    paths: &ToolPaths,
    request: &AdbForwardRequest,
    cleanup: &CleanupState,
    approval_required: bool,
    now_ms: i64,
    state_key: Option<&[u8; 32]>,
) {
    if !cleanup.has_work() && !approval_required {
        clear_workflow_state(&paths.workflow_state_path);
        return;
    }
    let state = PersistedWorkflowState {
        request: serde_json::to_value(request).unwrap_or(Value::Null),
        cleanup: serde_json::to_value(cleanup).unwrap_or(Value::Null),
        approval_required,
        updated_at: crate::time_util::format_unix_ms(now_ms),
    };
    let _ = save_workflow_state(&paths.workflow_state_path, &state, state_key);
}

/// Runs read-only preflight checks for a forwarding request.
pub async fn preflight(
    env: &WorkflowEnv<'_>,
    request: &AdbForwardRequest,
    broker_available: bool,
    cancel: &CancellationToken,
) -> Result<PreflightResult> {
    request.validate()?;
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 预检已取消。");
    }
    let mut checks = Vec::new();
    checks.push(PreflightCheck::new(
        "platform",
        "Windows 环境",
        if env.is_windows {
            PreflightState::Passed
        } else {
            PreflightState::Failed
        },
        if env.is_windows {
            "当前运行于 Windows。".to_string()
        } else {
            "原共享端口转发工作流仅在 Windows 上支持 portproxy；macOS 可使用 ADB forward/reverse。".to_string()
        },
    ));

    let adb_version = env
        .runner
        .run(
            ProcessRequest {
                program: env.adb_path.to_string(),
                args: vec!["version".to_string()],
                timeout: Duration::from_secs(4),
                stdin: None,
            },
            cancel,
        )
        .await;
    checks.push(PreflightCheck::new(
        "adb",
        "ADB 工具",
        if adb_version.success() {
            PreflightState::Passed
        } else {
            PreflightState::Failed
        },
        if adb_version.success() {
            compact_first_line(&adb_version.stdout)
        } else {
            format_failure(&adb_version)
        },
    ));

    let mut devices = Vec::new();
    let mut tcp_port = String::new();
    let mut forward_present = false;
    let mut forward_conflict = false;

    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 预检已取消。");
    }
    if adb_version.success() {
        let dev_res = env
            .runner
            .run(
                ProcessRequest {
                    program: env.adb_path.to_string(),
                    args: vec!["devices".to_string(), "-l".to_string()],
                    timeout: Duration::from_secs(8),
                    stdin: None,
                },
                cancel,
            )
            .await;
        if cancel.is_cancelled() {
            bail!("{ERR_COMMAND_CANCELLED}: 预检已取消。");
        }
        if dev_res.success() {
            devices = parse_adb_devices_detailed(&dev_res.stdout);
        }

        let selected = devices.iter().find(|d| d.id == request.device_serial);
        let state = selected.map(|d| d.state.as_str()).unwrap_or("missing");
        let dev_preflight = if state == "device" {
            PreflightState::Passed
        } else {
            PreflightState::Failed
        };
        let dev_detail = match selected {
            None => "当前设备列表中找不到所选序列号。".to_string(),
            Some(d) if state == "device" => format!(
                "{} · {} · {}已连接",
                d.model,
                display_device_id(&d.id),
                request.connection_mode.label()
            ),
            Some(d) => format!(
                "{} 当前状态为 {}，请恢复{}连接。",
                display_device_id(&d.id),
                state,
                request.connection_mode.label()
            ),
        };
        checks.push(PreflightCheck::new(
            "device",
            "所选 ADB 设备",
            dev_preflight,
            dev_detail,
        ));

        if state == "device" {
            if request.connection_mode == ConnectionMode::Wired {
                let prop = run_adb_serial(
                    env,
                    &request.device_serial,
                    &["shell", "getprop", "persist.adb.tcp.port"],
                    Duration::from_secs(6),
                    cancel,
                )
                .await;
                tcp_port = prop.stdout.trim().to_string();
                let desired_str = request.device_port.to_string();
                let (st, detail) = if !prop.success() {
                    (PreflightState::Failed, format_failure(&prop))
                } else if tcp_port == desired_str {
                    (
                        PreflightState::Passed,
                        format!("persist.adb.tcp.port 已为 {desired_str}。"),
                    )
                } else {
                    let shown = if tcp_port.is_empty() {
                        "<空>"
                    } else {
                        &tcp_port
                    };
                    (
                        PreflightState::Warning,
                        format!("当前值为 {shown}；运行时会设置为 {desired_str}。"),
                    )
                };
                checks.push(PreflightCheck::new("device-tcp", "设备 TCP 端口", st, detail));
            } else {
                tcp_port = network_port(&request.device_serial).to_string();
                checks.push(PreflightCheck::new(
                    "device-tcp",
                    "无线 ADB 会话",
                    PreflightState::Passed,
                    format!(
                        "{} 已通过网络 ADB 连接；不会修改设备 persist.adb.tcp.port。",
                        display_device_id(&request.device_serial)
                    ),
                ));
            }

            let forwards = run_adb_serial(
                env,
                &request.device_serial,
                &["forward", "--list"],
                Duration::from_secs(6),
                cancel,
            )
            .await;
            if forwards.success() {
                forward_present = has_adb_forward(
                    &forwards.stdout,
                    &request.device_serial,
                    request.local_forward_port,
                    request.device_port,
                );
                forward_conflict = has_adb_forward_conflict(
                    &forwards.stdout,
                    &request.device_serial,
                    request.local_forward_port,
                    request.device_port,
                );
            }
            let (st, detail) = if forward_conflict {
                (
                    PreflightState::Failed,
                    format!(
                        "tcp:{} 已被其他 ADB forward 占用；工作流不会覆盖它。",
                        request.local_forward_port
                    ),
                )
            } else if forward_present {
                (
                    PreflightState::Passed,
                    format!(
                        "tcp:{} 已转发至设备 tcp:{}。",
                        request.local_forward_port, request.device_port
                    ),
                )
            } else {
                (
                    PreflightState::Warning,
                    format!(
                        "运行时会创建 tcp:{} → tcp:{}。",
                        request.local_forward_port, request.device_port
                    ),
                )
            };
            checks.push(PreflightCheck::new("adb-forward", "ADB 主机转发", st, detail));
        }
    }

    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 预检已取消。");
    }
    let pp_res = read_portproxy_readonly(env.runner, env.is_windows, cancel).await;
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 预检已取消。");
    }
    let port_proxy_present = pp_res.success()
        && has_portproxy_rule(
            &pp_res.stdout,
            "0.0.0.0",
            request.shared_port,
            "127.0.0.1",
            request.local_forward_port,
        );
    let port_proxy_conflict = pp_res.success()
        && has_portproxy_conflict(
            &pp_res.stdout,
            "0.0.0.0",
            request.shared_port,
            "127.0.0.1",
            request.local_forward_port,
        );
    let (pp_state, pp_detail) = if !pp_res.success() {
        (PreflightState::Failed, format_failure(&pp_res))
    } else if port_proxy_conflict {
        (
            PreflightState::Failed,
            format!(
                "0.0.0.0:{} 已指向其他目标；工作流不会覆盖它。",
                request.shared_port
            ),
        )
    } else if port_proxy_present {
        (
            PreflightState::Passed,
            format!(
                "0.0.0.0:{} → 127.0.0.1:{} 已存在。",
                request.shared_port, request.local_forward_port
            ),
        )
    } else if broker_available {
        (
            PreflightState::Warning,
            "缺少规则；开始时会创建一次性 NetworkBroker 审批请求。".to_string(),
        )
    } else {
        (
            PreflightState::Failed,
            "缺少规则，NetworkBroker 当前不可用。".to_string(),
        )
    };
    checks.push(PreflightCheck::new(
        "portproxy",
        "Windows portproxy",
        pp_state,
        pp_detail,
    ));

    let local_endpoint = format!("127.0.0.1:{}", request.local_forward_port);
    let shared_endpoint = format!("127.0.0.1:{}", request.shared_port);
    let local_state = device_state(&devices, &local_endpoint);
    let shared_state = device_state(&devices, &shared_endpoint);
    let local_open = env
        .tcp
        .can_connect(
            "127.0.0.1".to_string(),
            request.local_forward_port,
            Duration::from_millis(800),
            cancel,
        )
        .await;
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 预检已取消。");
    }
    let shared_open = env
        .tcp
        .can_connect(
            "127.0.0.1".to_string(),
            request.shared_port,
            Duration::from_millis(800),
            cancel,
        )
        .await;
    if cancel.is_cancelled() {
        bail!("{ERR_COMMAND_CANCELLED}: 预检已取消。");
    }
    checks.push(endpoint_check(
        "local-endpoint",
        "本机直连端口",
        &local_endpoint,
        local_state,
        local_open,
        forward_present,
    ));
    checks.push(endpoint_check(
        "shared-endpoint",
        "Windows 共享端口",
        &shared_endpoint,
        shared_state,
        shared_open,
        port_proxy_present,
    ));

    let mut ssh_forward_available = false;
    let mut ssh_reachable = false;
    if request.include_ssh {
        let resolved_tunnel = resolve_ssh_executable(env.ssh_forward_path, env.is_windows);
        let check_exists = resolved_tunnel.is_some();
        ssh_forward_available = check_exists;
        checks.push(PreflightCheck::new(
            "ssh-forward",
            "SSH 隧道客户端",
            if check_exists {
                PreflightState::Passed
            } else {
                PreflightState::Failed
            },
            if let Some(resolved_path) = resolved_tunnel {
                resolved_path.to_string_lossy().into_owned()
            } else {
                format!("找不到 SSH 隧道客户端：{}", env.ssh_forward_path)
            },
        ));

        let ssh_bin = resolve_ssh_path(env.ssh_path, env.is_windows);
        let ssh_res = env
            .runner
            .run(
                ProcessRequest {
                    program: ssh_bin,
                    args: vec![
                        "-o".to_string(),
                        "BatchMode=yes".to_string(),
                        "-o".to_string(),
                        "ConnectTimeout=5".to_string(),
                        request.remote_host.clone(),
                        "true".to_string(),
                    ],
                    timeout: Duration::from_secs(8),
                    stdin: None,
                },
                cancel,
            )
            .await;
        ssh_reachable = ssh_res.success();
        checks.push(PreflightCheck::new(
            "ssh",
            "SSH 远端",
            if ssh_res.success() {
                PreflightState::Passed
            } else {
                PreflightState::Failed
            },
            if ssh_res.success() {
                format!("{} 可通过批处理模式连接。", request.remote_host)
            } else {
                format_failure(&ssh_res)
            },
        ));
    } else {
        checks.push(PreflightCheck::new(
            "ssh-forward",
            "SSH 远端",
            PreflightState::Skipped,
            "当前选择仅建立本机转发。".to_string(),
        ));
    }

    for check in &mut checks {
        check.detail = redact_sensitive(&check.detail, &request.device_serial);
    }
    tcp_port = redact_sensitive(&tcp_port, &request.device_serial);
    let can_run = checks.iter().all(|c| !c.is_blocking);
    let summary = if can_run {
        "预检通过，可以开始转发。".to_string()
    } else {
        "预检发现阻塞项，请先修复标红项目。".to_string()
    };

    Ok(PreflightResult {
        can_run,
        checks,
        device_tcp_port: tcp_port,
        adb_forward_present: forward_present,
        adb_forward_conflict: forward_conflict,
        port_proxy_present,
        port_proxy_conflict,
        local_endpoint_connected: local_state.eq_ignore_ascii_case("device"),
        shared_endpoint_connected: shared_state.eq_ignore_ascii_case("device"),
        devices,
        ssh_forward_available,
        ssh_reachable,
        summary,
    })
}

/// Runs the bounded forwarding workflow using default read-only broker resolution
/// (never executes elevated commands directly).
pub async fn run_forward(
    env: &WorkflowEnv<'_>,
    request: &AdbForwardRequest,
    previous_cleanup: Option<CleanupState>,
    reason: Option<&str>,
    cancel: &CancellationToken,
) -> Result<WorkflowResult> {
    let broker_rt = BrokerRuntime::default_readonly();
    run_forward_with_broker(env, &broker_rt, request, previous_cleanup, reason, false, cancel).await
}

/// Runs the bounded forwarding workflow aligned with `mpt-broker`'s two-step approval flow.
/// Only invokes `broker_rt.launcher` when `retry == true` AND a matching staged approval exists.
#[allow(clippy::too_many_arguments)]
pub async fn run_forward_with_broker(
    env: &WorkflowEnv<'_>,
    broker_rt: &BrokerRuntime<'_>,
    request: &AdbForwardRequest,
    previous_cleanup: Option<CleanupState>,
    reason: Option<&str>,
    retry: bool,
    cancel: &CancellationToken,
) -> Result<WorkflowResult> {
    request.validate()?;
    let mut tracker = StepTracker::new(
        pending_forward_steps(request.connection_mode),
        &request.device_serial,
        env.clock,
    );
    let persisted = load_persisted_workflow(env.paths, env.state_key);
    let mut cleanup = previous_cleanup.unwrap_or_else(|| {
        persisted
            .and_then(|p| {
                let prev_req: Option<AdbForwardRequest> = serde_json::from_value(p.request).ok();
                if prev_req.as_ref().is_some_and(|r| r.same_target(request)) {
                    serde_json::from_value(p.cleanup).ok()
                } else {
                    None
                }
            })
            .unwrap_or_default()
    });
    let mut approval_required = false;
    let mut broker_request_json: Option<Value> = None;

    let outcome = run_forward_inner(
        env,
        broker_rt,
        request,
        &mut cleanup,
        &mut tracker,
        reason,
        retry,
        &mut approval_required,
        &mut broker_request_json,
        cancel,
    )
    .await;

    let (success, canceled, message) = match outcome {
        Ok(msg) => (true, false, msg),
        Err(WorkflowAbort::Canceled(step_id)) => {
            tracker.emit(&step_id, StepState::Canceled, "用户取消了当前工作流。", "warning");
            (false, true, "工作流已取消，可以执行清理或重试。".to_string())
        }
        Err(WorkflowAbort::ApprovalRequired(step_id, msg)) => {
            tracker.emit(&step_id, StepState::ApprovalRequired, &msg, "warning");
            (false, false, "请通过 mpt-broker 完成管理员确认，然后点击批准并重试。".to_string())
        }
        Err(WorkflowAbort::Failed(step_id, msg)) => {
            tracker.emit(&step_id, StepState::Failed, &msg, "error");
            (false, false, msg)
        }
    };

    persist_session(
        env.paths,
        request,
        &cleanup,
        approval_required,
        env.clock.now_unix_ms(),
        env.state_key,
    );

    Ok(WorkflowResult {
        success,
        canceled,
        approval_required,
        message: redact_sensitive(&message, &request.device_serial),
        steps: tracker.steps,
        logs: tracker.logs,
        cleanup_state: cleanup,
        broker_request: broker_request_json,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_forward_inner(
    env: &WorkflowEnv<'_>,
    broker_rt: &BrokerRuntime<'_>,
    request: &AdbForwardRequest,
    cleanup: &mut CleanupState,
    tracker: &mut StepTracker,
    reason: Option<&str>,
    retry: bool,
    approval_required: &mut bool,
    broker_request_json: &mut Option<Value>,
    cancel: &CancellationToken,
) -> Result<String, WorkflowAbort> {
    let check_cancel = |step: &str| {
        if cancel.is_cancelled() {
            Err(WorkflowAbort::Canceled(step.to_string()))
        } else {
            Ok(())
        }
    };

    tracker.emit("preflight", StepState::Running, "正在执行只读预检。", "info");
    check_cancel("preflight")?;
    let broker_available = broker_rt.launch_resolver.resolve().is_ok();
    let pf = preflight(env, request, broker_available, cancel)
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if cancel.is_cancelled() || msg.contains(ERR_COMMAND_CANCELLED) {
                WorkflowAbort::Canceled("preflight".to_string())
            } else {
                WorkflowAbort::Failed("preflight".to_string(), msg)
            }
        })?;
    if !pf.can_run {
        let detail = pf
            .checks
            .iter()
            .filter(|c| c.is_blocking)
            .map(|c| c.detail.as_str())
            .collect::<Vec<_>>()
            .join(" · ");
        return Err(WorkflowAbort::Failed("preflight".to_string(), detail));
    }
    tracker.emit("preflight", StepState::Succeeded, &pf.summary, "success");

    // Step: portproxy (two-step approval via mpt-broker; NEVER direct elevation)
    check_cancel("portproxy")?;
    if !pf.port_proxy_present {
        let rule = request.portproxy_rule();
        if retry && cleanup.matches_pending_broker(ACTION_ENSURE, &rule) {
            let token = cleanup.pending_broker_token.clone().unwrap_or_default();
            let expected_digest = cleanup.pending_broker_digest.clone();
            tracker.emit(
                "portproxy",
                StepState::Running,
                "正在校验并执行一次性 mpt-broker 共享规则审批。",
                "info",
            );
            let outcome = approve_broker_request(
                env.paths,
                &token,
                expected_digest.as_deref(),
                broker_rt.launch_resolver,
                broker_rt.launcher,
                env.clock.now_unix_ms(),
                cancel,
            )
            .await;
            match outcome {
                BrokerExecutionOutcome::Applied { changed, message, .. } => {
                    let pp_after = read_portproxy_readonly(env.runner, env.is_windows, cancel).await;
                    let verified = pp_after.success()
                        && has_portproxy_rule(
                            &pp_after.stdout,
                            "0.0.0.0",
                            request.shared_port,
                            "127.0.0.1",
                            request.local_forward_port,
                        );
                    cleanup.clear_pending_broker();
                    cleanup.port_proxy_requested = false;
                    if !verified {
                        return Err(WorkflowAbort::Failed(
                            "portproxy".to_string(),
                            "Broker 已返回，但重新读取未检测到目标 portproxy 规则。".to_string(),
                        ));
                    }
                    cleanup.port_proxy_owned = changed;
                    tracker.emit(
                        "portproxy",
                        if changed {
                            StepState::Succeeded
                        } else {
                            StepState::Skipped
                        },
                        &message,
                        if changed { "success" } else { "warning" },
                    );
                }
                BrokerExecutionOutcome::ApprovalRequired { message } => {
                    *approval_required = true;
                    return Err(WorkflowAbort::ApprovalRequired("portproxy".to_string(), message));
                }
                BrokerExecutionOutcome::Failed {
                    code,
                    message,
                    delete_request,
                    ..
                } => {
                    if code == ERR_COMMAND_CANCELLED || cancel.is_cancelled() {
                        return Err(WorkflowAbort::Canceled("portproxy".to_string()));
                    }
                    if delete_request {
                        cleanup.clear_pending_broker();
                        cleanup.port_proxy_requested = false;
                    }
                    return Err(WorkflowAbort::Failed("portproxy".to_string(), message));
                }
            }
        } else {
            tracker.emit(
                "portproxy",
                StepState::Running,
                "正在生成 mpt-broker 共享规则审批请求。",
                "info",
            );
            let broker_launch = broker_rt
                .launch_resolver
                .resolve()
                .map_err(|e| WorkflowAbort::Failed("portproxy".to_string(), e))?;
            let pp_now = read_portproxy_readonly(env.runner, env.is_windows, cancel).await;
            check_cancel("portproxy")?;
            let current_rules = if pp_now.success() {
                parse_portproxy_output(&pp_now.stdout)
            } else {
                Vec::new()
            };
            let req_reason = reason
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Apply ADB forwarding portproxy rule through NetworkBroker.");
            let record = create_broker_request_for_broker(
                env.paths,
                &broker_launch,
                ACTION_ENSURE,
                ACTION_ID_APPLY,
                &[rule],
                &current_rules,
                None,
                req_reason,
                &[],
                env.clock.now_unix_ms(),
            )
            .map_err(|e| WorkflowAbort::Failed("portproxy".to_string(), e.to_string()))?;
            cleanup.port_proxy_requested = true;
            cleanup.record_pending_broker(&record);
            *approval_required = true;
            let short_tok = record.token.get(..8).unwrap_or(&record.token);
            let msg = format!(
                "已固定一次性管理员审批 {short_tok}。请由宿主 mpt-broker 审批并执行后点击批准并重试。"
            );
            *broker_request_json = Some(serde_json::to_value(record).unwrap_or(Value::Null));
            return Err(WorkflowAbort::ApprovalRequired("portproxy".to_string(), msg));
        }
    } else if cleanup.port_proxy_requested {
        cleanup.port_proxy_requested = false;
        cleanup.clear_pending_broker();
        tracker.emit(
            "portproxy",
            StepState::Skipped,
            "目标规则已存在，但当前执行未收到一次性 Broker 回执；规则按外部资源保留。",
            "warning",
        );
    } else {
        tracker.emit(
            "portproxy",
            StepState::Skipped,
            "目标 portproxy 规则已存在，视为外部资源并保持原有所有权。",
            "info",
        );
    }

    // Step: tunnel-cleanup
    check_cancel("tunnel-cleanup")?;
    if !request.include_ssh {
        tracker.emit(
            "tunnel-cleanup",
            StepState::Skipped,
            "仅本机模式无需处理 SSH 隧道。",
            "info",
        );
    } else if !cleanup.tunnel_process_ids.is_empty() || !cleanup.tunnel_ownership.is_empty() {
        tracker.emit(
            "tunnel-cleanup",
            StepState::Running,
            "正在关闭上一次尝试创建的 SSH 隧道。",
            "info",
        );
        let (stopped, remaining) =
            stop_verified_owned_tunnels(env.runner, &cleanup.tunnel_ownership, cancel).await;
        cleanup.tunnel_ownership = remaining.clone();
        cleanup.tunnel_process_ids = remaining.iter().map(|p| p.process_id).collect();
        cleanup.tunnel_started = !remaining.is_empty();
        if !remaining.is_empty() {
            return Err(WorkflowAbort::Failed(
                "tunnel-cleanup".to_string(),
                format!(
                    "仍有 {} 个本工作流隧道进程未退出，已保留进程标识供重试清理。",
                    remaining.len()
                ),
            ));
        }
        tracker.emit(
            "tunnel-cleanup",
            if stopped > 0 {
                StepState::Succeeded
            } else {
                StepState::Skipped
            },
            &if stopped > 0 {
                format!("已停止本工作流拥有的 {stopped} 个隧道进程。")
            } else {
                "持久化进程标识已失效；系统中的其他隧道进程保持运行。".to_string()
            },
            if stopped > 0 { "success" } else { "warning" },
        );
    } else {
        tracker.emit(
            "tunnel-cleanup",
            StepState::Skipped,
            "没有本工作流拥有的旧 SSH 隧道。",
            "info",
        );
    }

    // Step: device-ready
    check_cancel("device-ready")?;
    tracker.emit(
        "device-ready",
        StepState::Running,
        &format!("正在等待所选{}设备。", request.connection_mode.label()),
        "info",
    );
    let wait_res = run_adb_serial(
        env,
        &request.device_serial,
        &["wait-for-device"],
        Duration::from_secs(15),
        cancel,
    )
    .await;
    ensure_step_ok("device-ready", &wait_res, cancel)?;
    tracker.emit(
        "device-ready",
        StepState::Succeeded,
        &format!("{} ADB 设备已就绪。", request.connection_mode.label()),
        "success",
    );

    // Step: device-tcp
    check_cancel("device-tcp")?;
    if request.connection_mode == ConnectionMode::Wireless {
        tracker.emit(
            "device-tcp",
            StepState::Skipped,
            "无线设备已经通过网络 ADB 连接，不修改 persist.adb.tcp.port。",
            "info",
        );
    } else {
        tracker.emit(
            "device-tcp",
            StepState::Running,
            "正在读取 persist.adb.tcp.port。",
            "info",
        );
        let prop = run_adb_serial(
            env,
            &request.device_serial,
            &["shell", "getprop", "persist.adb.tcp.port"],
            Duration::from_secs(6),
            cancel,
        )
        .await;
        ensure_step_ok("device-tcp", &prop, cancel)?;
        let original = prop.stdout.trim().to_string();
        let target_port = request.device_port.to_string();
        if original != target_port {
            let set_res = run_adb_serial(
                env,
                &request.device_serial,
                &["shell", "setprop", "persist.adb.tcp.port", &target_port],
                Duration::from_secs(8),
                cancel,
            )
            .await;
            ensure_step_ok("device-tcp", &set_res, cancel)?;
            let verify_res = run_adb_serial(
                env,
                &request.device_serial,
                &["shell", "getprop", "persist.adb.tcp.port"],
                Duration::from_secs(6),
                cancel,
            )
            .await;
            ensure_step_ok("device-tcp", &verify_res, cancel)?;
            if verify_res.stdout.trim() != target_port {
                return Err(WorkflowAbort::Failed(
                    "device-tcp".to_string(),
                    "设备未保存目标 persist.adb.tcp.port 值。".to_string(),
                ));
            }
            cleanup.device_tcp_changed = true;
            cleanup.original_device_tcp_port = original;
            let tcpip_res = run_adb_serial(
                env,
                &request.device_serial,
                &["tcpip", &target_port],
                Duration::from_secs(12),
                cancel,
            )
            .await;
            ensure_step_ok("device-tcp", &tcpip_res, cancel)?;
            tracker.emit(
                "device-tcp",
                StepState::Succeeded,
                &format!("设备 ADB TCP 端口已切换到 {target_port}。"),
                "success",
            );
        } else {
            tracker.emit(
                "device-tcp",
                StepState::Skipped,
                &format!("设备已使用 TCP {target_port}。"),
                "info",
            );
        }
    }

    let wait2 = run_adb_serial(
        env,
        &request.device_serial,
        &["wait-for-device"],
        Duration::from_secs(15),
        cancel,
    )
    .await;
    ensure_step_ok("device-tcp", &wait2, cancel)?;

    // Step: adb-forward
    check_cancel("adb-forward")?;
    tracker.emit("adb-forward", StepState::Running, "正在创建 adb -a forward。", "info");
    let local_spec = format!("tcp:{}", request.local_forward_port);
    let device_spec = format!("tcp:{}", request.device_port);
    let fwd_res = run_adb_serial(
        env,
        &request.device_serial,
        &["-a", "forward", &local_spec, &device_spec],
        Duration::from_secs(10),
        cancel,
    )
    .await;
    if fwd_res.success() && !pf.adb_forward_present {
        cleanup.adb_forward_owned = true;
    }
    ensure_step_ok("adb-forward", &fwd_res, cancel)?;
    tracker.emit(
        "adb-forward",
        StepState::Succeeded,
        &format!(
            "tcp:{} → device tcp:{} 已建立。",
            request.local_forward_port, request.device_port
        ),
        "success",
    );

    // Steps: connect-local & connect-shared
    let local_ep = format!("127.0.0.1:{}", request.local_forward_port);
    let shared_ep = format!("127.0.0.1:{}", request.shared_port);
    connect_endpoint(
        env,
        "connect-local",
        &local_ep,
        pf.local_endpoint_connected,
        cleanup,
        tracker,
        cancel,
    )
    .await?;
    connect_endpoint(
        env,
        "connect-shared",
        &shared_ep,
        pf.shared_endpoint_connected,
        cleanup,
        tracker,
        cancel,
    )
    .await?;

    // Step: verify-local
    check_cancel("verify-local")?;
    tracker.emit(
        "verify-local",
        StepState::Running,
        "正在验证两个本机 ADB 端点。",
        "info",
    );
    let verified = scan_devices(env, cancel).await;
    let missing: Vec<&str> = [local_ep.as_str(), shared_ep.as_str()]
        .into_iter()
        .filter(|ep| !device_state(&verified, ep).eq_ignore_ascii_case("device"))
        .collect();
    if !missing.is_empty() {
        return Err(WorkflowAbort::Failed(
            "verify-local".to_string(),
            format!("以下端点尚未进入 device 状态：{}", missing.join(", ")),
        ));
    }
    tracker.emit(
        "verify-local",
        StepState::Succeeded,
        "两个本机 ADB 端点均为 device。",
        "success",
    );

    // Steps: ssh-tunnel & remote-aosp
    if !request.include_ssh {
        tracker.emit("ssh-tunnel", StepState::Skipped, "已选择仅本机转发。", "info");
        tracker.emit("remote-aosp", StepState::Skipped, "未执行远端 AOSP 操作。", "info");
    } else {
        check_cancel("ssh-tunnel")?;
        tracker.emit(
            "ssh-tunnel",
            StepState::Running,
            &format!("正在建立 {} 反向隧道。", request.remote_host),
            "info",
        );
        let reverse_spec = format!("{}:127.0.0.1:{}", request.shared_port, request.shared_port);
        let tunnel = env
            .runner
            .start_long_running(
                LongRunningRequest {
                    program: resolve_ssh_path(env.ssh_forward_path, env.is_windows),
                    args: vec![
                        "-CNg".to_string(),
                        "-o".to_string(),
                        "BatchMode=yes".to_string(),
                        "-o".to_string(),
                        "ExitOnForwardFailure=yes".to_string(),
                        "-o".to_string(),
                        "ConnectTimeout=8".to_string(),
                        "-o".to_string(),
                        "ServerAliveInterval=15".to_string(),
                        "-o".to_string(),
                        "ServerAliveCountMax=2".to_string(),
                        "-R".to_string(),
                        reverse_spec,
                        request.remote_host.clone(),
                    ],
                    startup_timeout: Duration::from_secs(3),
                },
                cancel,
            )
            .await;
        if !tunnel.started || tunnel.process_id == 0 {
            return Err(WorkflowAbort::Failed("ssh-tunnel".to_string(), tunnel.error));
        }
        cleanup.tunnel_started = true;
        cleanup.tunnel_process_ids = vec![tunnel.process_id];
        cleanup.tunnel_ownership = tunnel.ownership.into_iter().collect();
        persist_session(
            env.paths,
            request,
            cleanup,
            false,
            env.clock.now_unix_ms(),
            env.state_key,
        );
        check_cancel("ssh-tunnel")?;
        tracker.emit("ssh-tunnel", StepState::Succeeded, "SSH 反向隧道已建立。", "success");

        check_cancel("remote-aosp")?;
        tracker.emit(
            "remote-aosp",
            StepState::Running,
            "正在远端执行 AOSP adb kill/connect/remount。",
            "warning",
        );
        let ssh_bin = resolve_ssh_path(env.ssh_path, env.is_windows);
        let remote = env
            .runner
            .run(
                ProcessRequest {
                    program: ssh_bin,
                    args: vec![
                        "-o".to_string(),
                        "BatchMode=yes".to_string(),
                        "-o".to_string(),
                        "ConnectTimeout=8".to_string(),
                        request.remote_host.clone(),
                        "bash".to_string(),
                        "-s".to_string(),
                        "--".to_string(),
                        request.remote_adb_path.clone(),
                        request.shared_port.to_string(),
                    ],
                    timeout: Duration::from_secs(45),
                    stdin: Some(REMOTE_AOSP_SCRIPT.to_string()),
                },
                cancel,
            )
            .await;
        ensure_step_ok("remote-aosp", &remote, cancel)?;
        tracker.emit(
            "remote-aosp",
            StepState::Succeeded,
            "远端 AOSP adb 已连接并完成 remount。",
            "success",
        );
    }

    tracker.emit(
        "complete",
        StepState::Succeeded,
        if request.include_ssh {
            "本机与远端 AOSP 转发均已完成。"
        } else {
            "本机 ADB 转发已完成。"
        },
        "success",
    );
    Ok("ADB 转发工作流已完成。".to_string())
}

/// Cleans up resources owned by the workflow using default read-only broker resolution
/// (never invokes elevated commands directly).
pub async fn cleanup_forward(
    env: &WorkflowEnv<'_>,
    request: &AdbForwardRequest,
    cleanup: CleanupState,
    reason: Option<&str>,
    cancel: &CancellationToken,
) -> Result<WorkflowResult> {
    let broker_rt = BrokerRuntime::default_readonly();
    cleanup_forward_with_broker(env, &broker_rt, request, cleanup, reason, false, cancel).await
}

/// Cleans up resources owned by the workflow aligned with `mpt-broker`'s two-step removal flow.
#[allow(clippy::too_many_arguments)]
pub async fn cleanup_forward_with_broker(
    env: &WorkflowEnv<'_>,
    broker_rt: &BrokerRuntime<'_>,
    request: &AdbForwardRequest,
    mut cleanup: CleanupState,
    reason: Option<&str>,
    retry: bool,
    cancel: &CancellationToken,
) -> Result<WorkflowResult> {
    request.validate()?;
    let mut tracker = StepTracker::new(
        pending_cleanup_steps(),
        &request.device_serial,
        env.clock,
    );
    let mut approval_required = false;
    let mut broker_request_json: Option<Value> = None;

    let outcome = cleanup_inner(
        env,
        broker_rt,
        request,
        &mut cleanup,
        &mut tracker,
        reason,
        retry,
        &mut approval_required,
        &mut broker_request_json,
        cancel,
    )
    .await;

    let (success, canceled, message) = match outcome {
        Ok(msg) => (true, false, msg),
        Err(WorkflowAbort::Canceled(step_id)) => {
            tracker.emit(&step_id, StepState::Canceled, "清理已取消。", "warning");
            (false, true, "清理已取消，可以重试。".to_string())
        }
        Err(WorkflowAbort::ApprovalRequired(step_id, msg)) => {
            tracker.emit(&step_id, StepState::ApprovalRequired, &msg, "warning");
            (false, false, "请通过 mpt-broker 完成清理审批。".to_string())
        }
        Err(WorkflowAbort::Failed(step_id, msg)) => {
            tracker.emit(&step_id, StepState::Failed, &msg, "error");
            (false, false, msg)
        }
    };

    persist_session(
        env.paths,
        request,
        &cleanup,
        approval_required,
        env.clock.now_unix_ms(),
        env.state_key,
    );

    Ok(WorkflowResult {
        success,
        canceled,
        approval_required,
        message: redact_sensitive(&message, &request.device_serial),
        steps: tracker.steps,
        logs: tracker.logs,
        cleanup_state: cleanup,
        broker_request: broker_request_json,
    })
}

#[allow(clippy::too_many_arguments)]
async fn cleanup_inner(
    env: &WorkflowEnv<'_>,
    broker_rt: &BrokerRuntime<'_>,
    request: &AdbForwardRequest,
    cleanup: &mut CleanupState,
    tracker: &mut StepTracker,
    reason: Option<&str>,
    retry: bool,
    approval_required: &mut bool,
    broker_request_json: &mut Option<Value>,
    cancel: &CancellationToken,
) -> Result<String, WorkflowAbort> {
    let check_cancel = |step: &str| {
        if cancel.is_cancelled() {
            Err(WorkflowAbort::Canceled(step.to_string()))
        } else {
            Ok(())
        }
    };

    // 1. Tunnel
    check_cancel("cleanup-tunnel")?;
    if !cleanup.tunnel_process_ids.is_empty() || !cleanup.tunnel_ownership.is_empty() {
        tracker.emit("cleanup-tunnel", StepState::Running, "正在停止 ssh-forward。", "info");
        let (stopped, remaining) =
            stop_verified_owned_tunnels(env.runner, &cleanup.tunnel_ownership, cancel).await;
        cleanup.tunnel_ownership = remaining.clone();
        cleanup.tunnel_process_ids = remaining.iter().map(|p| p.process_id).collect();
        cleanup.tunnel_started = !remaining.is_empty();
        if !remaining.is_empty() {
            return Err(WorkflowAbort::Failed(
                "cleanup-tunnel".to_string(),
                format!(
                    "仍有 {} 个本工作流隧道进程未退出，进程标识已保留，可以重试清理。",
                    remaining.len()
                ),
            ));
        }
        tracker.emit(
            "cleanup-tunnel",
            if stopped > 0 {
                StepState::Cleaned
            } else {
                StepState::Skipped
            },
            if stopped > 0 {
                "SSH 隧道已停止。"
            } else {
                "未找到与持久化身份一致的本工具隧道；其他进程保持运行。"
            },
            if stopped > 0 { "success" } else { "warning" },
        );
    } else if cleanup.tunnel_started {
        cleanup.tunnel_started = false;
        tracker.emit(
            "cleanup-tunnel",
            StepState::Skipped,
            "缺少可验证的本工作流进程标识，已保留系统中的其他 ssh-forward 进程。",
            "warning",
        );
    } else {
        tracker.emit(
            "cleanup-tunnel",
            StepState::Skipped,
            "本次工作流没有创建 SSH 隧道。",
            "info",
        );
    }

    // 2. Connected endpoints (remove each endpoint immediately after disconnect succeeds so
    // cancellation or partial failure never loses progress or leaves stale state).
    check_cancel("cleanup-connections")?;
    if !cleanup.connected_endpoints.is_empty() {
        tracker.emit(
            "cleanup-connections",
            StepState::Running,
            "正在断开工作流创建的 ADB 端点。",
            "info",
        );
        let endpoints = cleanup.connected_endpoints.clone();
        let mut remaining = Vec::new();
        let mut first_abort: Option<WorkflowAbort> = None;
        for (idx, endpoint) in endpoints.iter().enumerate() {
            if cancel.is_cancelled() {
                remaining.extend(endpoints[idx..].iter().cloned());
                first_abort = Some(WorkflowAbort::Canceled("cleanup-connections".to_string()));
                break;
            }
            let res = env
                .runner
                .run(
                    ProcessRequest {
                        program: env.adb_path.to_string(),
                        args: vec!["disconnect".to_string(), endpoint.clone()],
                        timeout: Duration::from_secs(6),
                        stdin: None,
                    },
                    cancel,
                )
                .await;
            if let Err(abort) = ensure_step_ok("cleanup-connections", &res, cancel) {
                remaining.extend(endpoints[idx..].iter().cloned());
                first_abort = Some(abort);
                break;
            }
        }
        cleanup.connected_endpoints = remaining;
        if let Some(abort) = first_abort {
            return Err(abort);
        }
        tracker.emit(
            "cleanup-connections",
            StepState::Cleaned,
            "工作流创建的 ADB 端点已断开。",
            "success",
        );
    } else {
        tracker.emit(
            "cleanup-connections",
            StepState::Skipped,
            "没有需要断开的 ADB 端点。",
            "info",
        );
    }

    // 3. Owned adb forward
    check_cancel("cleanup-forward")?;
    if cleanup.adb_forward_owned {
        tracker.emit(
            "cleanup-forward",
            StepState::Running,
            "正在移除 adb forward。",
            "info",
        );
        let local_spec = format!("tcp:{}", request.local_forward_port);
        let res = run_adb_serial(
            env,
            &request.device_serial,
            &["forward", "--remove", &local_spec],
            Duration::from_secs(8),
            cancel,
        )
        .await;
        ensure_step_ok("cleanup-forward", &res, cancel)?;
        cleanup.adb_forward_owned = false;
        tracker.emit(
            "cleanup-forward",
            StepState::Cleaned,
            "主机 ADB 转发已移除。",
            "success",
        );
    } else {
        tracker.emit(
            "cleanup-forward",
            StepState::Skipped,
            "原有 ADB forward 保持不变。",
            "info",
        );
    }

    // 4. Device TCP property
    check_cancel("cleanup-device")?;
    if cleanup.device_tcp_changed {
        tracker.emit(
            "cleanup-device",
            StepState::Running,
            "正在恢复设备 ADB TCP 设置。",
            "info",
        );
        let (prop_val, use_usb) = match cleanup.original_device_tcp_port.trim().parse::<u16>() {
            Ok(p) if p >= 1 => (p.to_string(), false),
            _ => ("-1".to_string(), true),
        };
        let set_res = run_adb_serial(
            env,
            &request.device_serial,
            &["shell", "setprop", "persist.adb.tcp.port", &prop_val],
            Duration::from_secs(8),
            cancel,
        )
        .await;
        ensure_step_ok("cleanup-device", &set_res, cancel)?;
        let mode_args: Vec<&str> = if use_usb {
            vec!["usb"]
        } else {
            vec!["tcpip", &prop_val]
        };
        let mode_res = run_adb_serial(
            env,
            &request.device_serial,
            &mode_args,
            Duration::from_secs(12),
            cancel,
        )
        .await;
        ensure_step_ok("cleanup-device", &mode_res, cancel)?;
        cleanup.device_tcp_changed = false;
        tracker.emit(
            "cleanup-device",
            StepState::Cleaned,
            "设备 ADB 模式已恢复。",
            "success",
        );
    } else {
        tracker.emit(
            "cleanup-device",
            StepState::Skipped,
            "设备 TCP 设置未被本次工作流修改。",
            "info",
        );
    }

    // 5. Owned portproxy rule -> ALWAYS via mpt-broker, never direct elevated command
    check_cancel("cleanup-portproxy")?;
    if cleanup.port_proxy_owned {
        let rule = request.portproxy_rule();
        if retry && cleanup.matches_pending_broker(ACTION_REMOVE, &rule) {
            let token = cleanup.pending_broker_token.clone().unwrap_or_default();
            let expected_digest = cleanup.pending_broker_digest.clone();
            tracker.emit(
                "cleanup-portproxy",
                StepState::Running,
                "正在校验并执行一次性 mpt-broker 清理审批。",
                "info",
            );
            let outcome = approve_broker_request(
                env.paths,
                &token,
                expected_digest.as_deref(),
                broker_rt.launch_resolver,
                broker_rt.launcher,
                env.clock.now_unix_ms(),
                cancel,
            )
            .await;
            match outcome {
                BrokerExecutionOutcome::Applied { message, .. } => {
                    let pp_after = read_portproxy_readonly(env.runner, env.is_windows, cancel).await;
                    let still_present = pp_after.success()
                        && has_portproxy_rule(
                            &pp_after.stdout,
                            "0.0.0.0",
                            request.shared_port,
                            "127.0.0.1",
                            request.local_forward_port,
                        );
                    cleanup.clear_pending_broker();
                    if still_present {
                        return Err(WorkflowAbort::Failed(
                            "cleanup-portproxy".to_string(),
                            "Broker 已返回，但重新读取仍检测到目标 portproxy 规则。".to_string(),
                        ));
                    }
                    cleanup.port_proxy_owned = false;
                    cleanup.port_proxy_requested = false;
                    tracker.emit("cleanup-portproxy", StepState::Cleaned, &message, "success");
                }
                BrokerExecutionOutcome::ApprovalRequired { message } => {
                    *approval_required = true;
                    return Err(WorkflowAbort::ApprovalRequired(
                        "cleanup-portproxy".to_string(),
                        message,
                    ));
                }
                BrokerExecutionOutcome::Failed {
                    code,
                    message,
                    delete_request,
                    ..
                } => {
                    if code == ERR_COMMAND_CANCELLED || cancel.is_cancelled() {
                        return Err(WorkflowAbort::Canceled("cleanup-portproxy".to_string()));
                    }
                    if delete_request {
                        cleanup.clear_pending_broker();
                    }
                    return Err(WorkflowAbort::Failed("cleanup-portproxy".to_string(), message));
                }
            }
        } else {
            tracker.emit(
                "cleanup-portproxy",
                StepState::Running,
                "正在生成 mpt-broker 移除共享规则审批请求。",
                "info",
            );
            let broker_launch = broker_rt
                .launch_resolver
                .resolve()
                .map_err(|e| WorkflowAbort::Failed("cleanup-portproxy".to_string(), e))?;
            let pp_now = read_portproxy_readonly(env.runner, env.is_windows, cancel).await;
            check_cancel("cleanup-portproxy")?;
            let current_rules = if pp_now.success() {
                parse_portproxy_output(&pp_now.stdout)
            } else {
                Vec::new()
            };
            let req_reason = reason
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Remove workflow-owned ADB portproxy rule through NetworkBroker.");
            let record = create_broker_request_for_broker(
                env.paths,
                &broker_launch,
                ACTION_REMOVE,
                ACTION_ID_REMOVE,
                &[rule],
                &current_rules,
                None,
                req_reason,
                &[],
                env.clock.now_unix_ms(),
            )
            .map_err(|e| WorkflowAbort::Failed("cleanup-portproxy".to_string(), e.to_string()))?;
            cleanup.record_pending_broker(&record);
            *approval_required = true;
            let short_tok = record.token.get(..8).unwrap_or(&record.token);
            let msg = format!(
                "已固定一次性清理审批 {short_tok}。请由宿主 mpt-broker 审批并执行后再次清理。"
            );
            *broker_request_json = Some(serde_json::to_value(record).unwrap_or(Value::Null));
            return Err(WorkflowAbort::ApprovalRequired(
                "cleanup-portproxy".to_string(),
                msg,
            ));
        }
    } else if cleanup.port_proxy_requested {
        cleanup.port_proxy_requested = false;
        cleanup.clear_pending_broker();
        tracker.emit(
            "cleanup-portproxy",
            StepState::Skipped,
            "工作流只发出了审批请求，未取得规则所有权；现有 Windows 规则保持不变。",
            "info",
        );
    } else {
        tracker.emit(
            "cleanup-portproxy",
            StepState::Skipped,
            "工作流未创建 Windows 共享规则。",
            "info",
        );
    }

    Ok("工作流资源已清理。".to_string())
}

async fn connect_endpoint(
    env: &WorkflowEnv<'_>,
    step_id: &str,
    endpoint: &str,
    was_connected: bool,
    cleanup: &mut CleanupState,
    tracker: &mut StepTracker,
    cancel: &CancellationToken,
) -> Result<(), WorkflowAbort> {
    if was_connected {
        tracker.emit(
            step_id,
            StepState::Skipped,
            &format!("{endpoint} 已处于 device 状态。"),
            "info",
        );
        return Ok(());
    }
    tracker.emit(step_id, StepState::Running, &format!("正在连接 {endpoint}。"), "info");
    let mut attempted_connect = false;
    for attempt in 1..=MAX_CONNECT_ATTEMPTS {
        if cancel.is_cancelled() {
            return Err(WorkflowAbort::Canceled(step_id.to_string()));
        }
        let devices = scan_devices(env, cancel).await;
        let state = device_state(&devices, endpoint);
        if state.eq_ignore_ascii_case("device") {
            if attempted_connect {
                cleanup.add_connected_endpoint(endpoint);
            }
            tracker.emit(
                step_id,
                StepState::Succeeded,
                &format!("{endpoint} 已连接。"),
                "success",
            );
            return Ok(());
        }
        if state.eq_ignore_ascii_case("unauthorized") {
            return Err(WorkflowAbort::Failed(
                step_id.to_string(),
                format!("{endpoint} 状态为 unauthorized，请先确认 ADB 授权。"),
            ));
        }
        if state.eq_ignore_ascii_case("offline") {
            tracker.log(
                step_id,
                "warning",
                &format!("{endpoint} 为 offline，先执行 adb disconnect。"),
            );
            let disc = env
                .runner
                .run(
                    ProcessRequest {
                        program: env.adb_path.to_string(),
                        args: vec!["disconnect".to_string(), endpoint.to_string()],
                        timeout: Duration::from_secs(6),
                        stdin: None,
                    },
                    cancel,
                )
                .await;
            tracker.log(
                step_id,
                if disc.success() { "info" } else { "warning" },
                &if disc.success() {
                    format!("已断开 offline 端点 {endpoint}。")
                } else {
                    format!("断开 {endpoint} 时返回：{}", format_failure(&disc))
                },
            );
        }

        attempted_connect = true;
        let conn = env
            .runner
            .run(
                ProcessRequest {
                    program: env.adb_path.to_string(),
                    args: vec!["connect".to_string(), endpoint.to_string()],
                    timeout: Duration::from_secs(7),
                    stdin: None,
                },
                cancel,
            )
            .await;
        let msg = first_non_empty(&[&conn.stdout, &conn.stderr, &format_failure(&conn)]);
        tracker.log(
            step_id,
            if conn.success() { "info" } else { "warning" },
            &format!("第 {attempt}/{MAX_CONNECT_ATTEMPTS} 次连接：{msg}"),
        );
        if !env.clock.sleep(Duration::from_millis(500), cancel).await {
            return Err(WorkflowAbort::Canceled(step_id.to_string()));
        }
    }

    let final_devices = scan_devices(env, cancel).await;
    if !device_state(&final_devices, endpoint).eq_ignore_ascii_case("device") {
        return Err(WorkflowAbort::Failed(
            step_id.to_string(),
            format!("{endpoint} 在 {MAX_CONNECT_ATTEMPTS} 次有界尝试后仍未进入 device 状态。"),
        ));
    }
    if attempted_connect {
        cleanup.add_connected_endpoint(endpoint);
    }
    tracker.emit(
        step_id,
        StepState::Succeeded,
        &format!("{endpoint} 已连接。"),
        "success",
    );
    Ok(())
}

async fn stop_verified_owned_tunnels(
    runner: &dyn ProcessRunner,
    expected_list: &[OwnedProcess],
    cancel: &CancellationToken,
) -> (usize, Vec<OwnedProcess>) {
    let mut verified = Vec::new();
    let mut unresolved = Vec::new();

    for (idx, expected) in expected_list.iter().enumerate() {
        if cancel.is_cancelled() {
            unresolved.extend(expected_list[idx..].iter().cloned());
            break;
        }
        let actual = runner.get_process_identity(expected.process_id, cancel).await;
        if let Some(actual) = actual {
            let exe_matches = actual
                .executable_path
                .eq_ignore_ascii_case(&expected.executable_path)
                || (is_ssh_tunnel_executable(&actual.executable_path)
                    && is_ssh_tunnel_executable(&expected.executable_path));
            if actual.start_time_unix_ms == expected.start_time_unix_ms
                && (actual.ownership_token.is_empty() || actual.ownership_token == expected.ownership_token)
                && !expected.executable_path.is_empty()
                && exe_matches
            {
                verified.push(expected.clone());
                continue;
            }
        } else if !expected.executable_path.is_empty() {
            let name = std::path::Path::new(&expected.executable_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let ids = runner.find_process_ids(name, cancel).await;
            if ids.contains(&expected.process_id) {
                unresolved.push(expected.clone());
                continue;
            }
        }
    }

    if verified.is_empty() || cancel.is_cancelled() {
        unresolved.extend(verified);
        return (0, unresolved);
    }

    let pids: Vec<u32> = verified.iter().map(|p| p.process_id).collect();
    let res = runner.stop_processes(pids, cancel).await;
    let stopped_count = verified
        .iter()
        .filter(|p| {
            res.stopped_process_ids.contains(&p.process_id)
                && !res.remaining_process_ids.contains(&p.process_id)
        })
        .count();
    let mut remaining: Vec<OwnedProcess> = verified
        .into_iter()
        .filter(|p| {
            res.remaining_process_ids.contains(&p.process_id)
                || !res.stopped_process_ids.contains(&p.process_id)
        })
        .collect();
    remaining.extend(unresolved);
    (stopped_count, remaining)
}

async fn scan_devices(env: &WorkflowEnv<'_>, cancel: &CancellationToken) -> Vec<AdbDevice> {
    let res = env
        .runner
        .run(
            ProcessRequest {
                program: env.adb_path.to_string(),
                args: vec!["devices".to_string(), "-l".to_string()],
                timeout: Duration::from_secs(8),
                stdin: None,
            },
            cancel,
        )
        .await;
    if res.success() {
        parse_adb_devices_detailed(&res.stdout)
    } else {
        Vec::new()
    }
}

async fn run_adb_serial(
    env: &WorkflowEnv<'_>,
    serial: &str,
    extra: &[&str],
    timeout: Duration,
    cancel: &CancellationToken,
) -> ProcessResult {
    let mut args = vec!["-s".to_string(), serial.to_string()];
    args.extend(extra.iter().map(|s| s.to_string()));
    env.runner
        .run(
            ProcessRequest {
                program: env.adb_path.to_string(),
                args,
                timeout,
                stdin: None,
            },
            cancel,
        )
        .await
}

fn device_state<'a>(devices: &'a [AdbDevice], endpoint: &str) -> &'a str {
    devices
        .iter()
        .find(|d| d.id.eq_ignore_ascii_case(endpoint))
        .map(|d| d.state.as_str())
        .unwrap_or("missing")
}

fn endpoint_check(
    id: &str,
    title: &str,
    endpoint: &str,
    dev_state: &str,
    port_open: bool,
    infra_present: bool,
) -> PreflightCheck {
    let state = if dev_state.eq_ignore_ascii_case("device") {
        PreflightState::Passed
    } else if port_open && !infra_present && !dev_state.eq_ignore_ascii_case("offline") {
        PreflightState::Failed
    } else {
        PreflightState::Warning
    };
    let detail = match state {
        PreflightState::Passed => format!("{endpoint} 已处于 device 状态。"),
        PreflightState::Failed => format!("{endpoint} 已被未知服务占用。"),
        _ if dev_state.eq_ignore_ascii_case("offline") => {
            format!("{endpoint} 为 offline，运行时会先断开再重连。")
        }
        _ => format!("{endpoint} 尚未连接，运行时最多尝试 {MAX_CONNECT_ATTEMPTS} 次。"),
    };
    PreflightCheck::new(id, title, state, detail)
}

fn ensure_step_ok(
    step_id: &str,
    result: &ProcessResult,
    cancel: &CancellationToken,
) -> Result<(), WorkflowAbort> {
    if cancel.is_cancelled() {
        return Err(WorkflowAbort::Canceled(step_id.to_string()));
    }
    if result.success() {
        Ok(())
    } else {
        Err(WorkflowAbort::Failed(step_id.to_string(), format_failure(result)))
    }
}

fn format_failure(result: &ProcessResult) -> String {
    if result.timed_out {
        return first_non_empty(&[&result.stderr, "命令超时。"]);
    }
    if !result.started {
        return first_non_empty(&[&result.stderr, "命令未能启动。"]);
    }
    let body = first_non_empty(&[&result.stderr, &result.stdout, "没有输出"]);
    format!("命令退出码 {}：{body}", result.exit_code)
}

fn first_non_empty(values: &[&str]) -> String {
    values
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

enum WorkflowAbort {
    Canceled(String),
    ApprovalRequired(String, String),
    Failed(String, String),
}

struct StepTracker {
    steps: Vec<WorkflowStep>,
    logs: Vec<WorkflowLog>,
    device_serial: String,
    now_ms: i64,
}

impl StepTracker {
    fn new(steps: Vec<WorkflowStep>, device_serial: &str, clock: &dyn Clock) -> Self {
        Self {
            steps,
            logs: Vec::new(),
            device_serial: device_serial.to_string(),
            now_ms: clock.now_unix_ms(),
        }
    }

    fn emit(&mut self, step_id: &str, state: StepState, message: &str, level: &str) {
        let safe = display_text(message, Some(&self.device_serial));
        let title = if let Some(step) = self.steps.iter_mut().find(|s| s.id == step_id) {
            step.state = state;
            step.detail = safe.clone();
            step.title.clone()
        } else {
            self.steps.push(WorkflowStep {
                id: step_id.to_string(),
                title: step_id.to_string(),
                state,
                detail: safe.clone(),
            });
            step_id.to_string()
        };
        self.push_log(step_id, &title, level, safe);
    }

    fn log(&mut self, step_id: &str, level: &str, message: &str) {
        let safe = display_text(message, Some(&self.device_serial));
        let title = self
            .steps
            .iter()
            .find(|s| s.id == step_id)
            .map(|s| s.title.clone())
            .unwrap_or_else(|| step_id.to_string());
        self.push_log(step_id, &title, level, safe);
    }

    fn push_log(&mut self, step_id: &str, step_title: &str, level: &str, message: String) {
        self.logs.push(WorkflowLog {
            time: crate::time_util::format_unix_ms(self.now_ms),
            step_id: step_id.to_string(),
            step_title: step_title.to_string(),
            level: level.to_string(),
            message,
        });
        if self.logs.len() > 200 {
            let overflow = self.logs.len() - 200;
            self.logs.drain(..overflow);
        }
    }
}
