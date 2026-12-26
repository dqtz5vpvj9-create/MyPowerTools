//! MCP tool catalog, strict string-only enums, JSON schemas, and dispatch
//! matching `src/MyPowerTools.TransferMcp/TransferTools.cs`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::invoker::{CallToolResult, CancelSignal, TransferAccess};

/// Transport route selection for shared assistant sends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayRoute {
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "quark")]
    Quark,
}

impl RelayRoute {
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Quark => "quark",
        }
    }
}

/// Persistent cloud relay policy mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloudMode {
    #[serde(rename = "auto")]
    Auto,
    #[default]
    #[serde(rename = "cloud-only")]
    CloudOnly,
    #[serde(rename = "public-relay")]
    PublicRelay,
}

impl CloudMode {
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::CloudOnly => "cloud-only",
            Self::PublicRelay => "public-relay",
        }
    }
}

/// Supported cloud storage providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloudProvider {
    #[serde(rename = "quark")]
    Quark,
    #[serde(rename = "baidu")]
    Baidu,
}

impl CloudProvider {
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Quark => "quark",
            Self::Baidu => "baidu",
        }
    }
}

/// Credential type accepted by `mpt_cloud_complete`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CredentialKind {
    #[serde(rename = "cookie")]
    Cookie,
    #[serde(rename = "refreshToken")]
    RefreshToken,
}

impl CredentialKind {
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Cookie => "cookie",
            Self::RefreshToken => "refreshToken",
        }
    }
}

#[derive(Debug, Deserialize)]
struct SendFilesArgs {
    device: String,
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    text: String,
    #[serde(default = "default_true")]
    wait_for_receipt: bool,
    #[serde(default = "default_timeout_seconds")]
    timeout_seconds: i64,
}

#[derive(Debug, Deserialize)]
struct SendSharedArgs {
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    receipt_from: String,
    #[serde(default)]
    via: RelayRoute,
    #[serde(default = "default_true")]
    wait_for_receipt: bool,
    #[serde(default = "default_timeout_seconds")]
    timeout_seconds: i64,
}

#[derive(Debug, Deserialize)]
struct ReceiptsArgs {
    #[serde(default)]
    item_ids: Option<Vec<String>>,
    #[serde(default)]
    receiver: String,
}

#[derive(Debug, Deserialize)]
struct WaitReceiptsArgs {
    #[serde(default)]
    item_ids: Option<Vec<String>>,
    #[serde(default)]
    receiver: String,
    #[serde(default = "default_timeout_seconds")]
    timeout_seconds: i64,
}

#[derive(Debug, Deserialize)]
struct CancelArgs {
    item_id: String,
}

#[derive(Debug, Deserialize)]
struct DropCreateArgs {
    file: String,
    #[serde(default = "default_drop_ttl")]
    ttl_seconds: i64,
    #[serde(default)]
    max_downloads: i64,
}

#[derive(Debug, Deserialize)]
struct DropRevokeArgs {
    drop_id: String,
}

#[derive(Debug, Deserialize)]
struct InvitationFileArgs {
    invitation_file: String,
}

#[derive(Debug, Deserialize)]
struct CloudSelectArgs {
    account_id: String,
    #[serde(default)]
    mode: CloudMode,
}

#[derive(Debug, Deserialize)]
struct CloudAuthorizeArgs {
    provider: CloudProvider,
}

#[derive(Debug, Deserialize)]
struct CloudCompleteArgs {
    operation_id: String,
    credential_file: String,
    kind: CredentialKind,
}

fn default_true() -> bool {
    true
}

fn default_timeout_seconds() -> i64 {
    600
}

fn default_drop_ttl() -> i64 {
    1800
}

fn svec<const N: usize>(items: [&str; N]) -> Vec<String> {
    items.into_iter().map(str::to_owned).collect()
}

fn empty_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
    })
}

fn tool_def(
    name: &str,
    description: &str,
    read_only: bool,
    destructive: bool,
    input_schema: Value,
) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": destructive,
        }
    })
}

/// Returns the exact 18 MCP tool descriptors advertised by `tools/list`.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "mpt_status",
            "查看本机 MPT 传输服务及文件助手状态。不会启动第二个传输实例。",
            true,
            false,
            empty_schema(),
        ),
        tool_def(
            "mpt_devices",
            "列出设备及稳定 deviceId。发送前使用此工具选择真实接收设备。",
            true,
            false,
            empty_schema(),
        ),
        tool_def(
            "mpt_conversations",
            "列出文件助手共享会话和设备私聊。共享会话对其全部成员可见。",
            true,
            false,
            empty_schema(),
        ),
        tool_def(
            "mpt_send_files",
            "向一个已配对设备私聊发送本机文件/文字。成功等待要求该设备真实接收回执。\n\nfiles 是 MCP 所在主机的路径。此私聊通道尚不支持夸克中转；不要把私聊\n自动改成共享会话。超时仍保留待发项，可用 mpt_wait_receipts 查询。",
            false,
            false,
            json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "files": { "type": ["array", "null"], "items": { "type": "string" }, "default": null },
                    "text": { "type": "string", "default": "" },
                    "wait_for_receipt": { "type": "boolean", "default": true },
                    "timeout_seconds": { "type": "integer", "default": 600 }
                },
                "required": ["device"]
            }),
        ),
        tool_def(
            "mpt_send_shared",
            "向当前共享会话发送内容，全部共享成员可见。先用 mpt_conversations 确认 shared.publicRoomState：public 才是服务器公屏；其他状态可能是私人共享会话。加入服务器公屏用 mpt_join_public。\n\n大文件可选 via=quark，要求本机已连接夸克、设为默认并开启 cloud-only。\nreceipt_from 指定要等待回执的设备，不改变公屏可见范围。超时不删除待发项。",
            false,
            false,
            json!({
                "type": "object",
                "properties": {
                    "files": { "type": ["array", "null"], "items": { "type": "string" }, "default": null },
                    "text": { "type": "string", "default": "" },
                    "receipt_from": { "type": "string", "default": "" },
                    "via": { "type": "string", "enum": ["auto", "quark"], "default": "auto" },
                    "wait_for_receipt": { "type": "boolean", "default": true },
                    "timeout_seconds": { "type": "integer", "default": 600 }
                }
            }),
        ),
        tool_def(
            "mpt_receipts",
            "查询各条消息的真实接收回执。已排队或已上传不等于已送达。",
            true,
            false,
            json!({
                "type": "object",
                "properties": {
                    "item_ids": { "type": ["array", "null"], "items": { "type": "string" }, "default": null },
                    "receiver": { "type": "string", "default": "" }
                }
            }),
        ),
        tool_def(
            "mpt_wait_receipts",
            "等待每条消息的接收回执；指定 receiver 时其他设备的回执不算成功。",
            true,
            false,
            json!({
                "type": "object",
                "properties": {
                    "item_ids": { "type": ["array", "null"], "items": { "type": "string" }, "default": null },
                    "receiver": { "type": "string", "default": "" },
                    "timeout_seconds": { "type": "integer", "default": 600 }
                }
            }),
        ),
        tool_def(
            "mpt_cancel",
            "取消指定待发消息。不会批量清空队列。",
            false,
            true,
            json!({
                "type": "object",
                "properties": {
                    "item_id": { "type": "string" }
                },
                "required": ["item_id"]
            }),
        ),
        tool_def(
            "mpt_drop_create",
            "为本机文件生成限时浏览器直下链接（无需对方安装 App），返回 Tailscale/局域网下载地址。",
            false,
            false,
            json!({
                "type": "object",
                "properties": {
                    "file": { "type": "string" },
                    "ttl_seconds": { "type": "integer", "default": 1800 },
                    "max_downloads": { "type": "integer", "default": 0 }
                },
                "required": ["file"]
            }),
        ),
        tool_def(
            "mpt_drop_list",
            "列出当前有效的浏览器直下链接及其下载次数和有效期。",
            true,
            false,
            empty_schema(),
        ),
        tool_def(
            "mpt_drop_revoke",
            "撤销指定的浏览器直下链接，撤销后原链接返回 410 Gone。",
            false,
            true,
            json!({
                "type": "object",
                "properties": {
                    "drop_id": { "type": "string" }
                },
                "required": ["drop_id"]
            }),
        ),
        tool_def(
            "mpt_cloud_accounts",
            "查看本机网盘账号、默认账号和中转策略，不返回账号凭据。",
            true,
            false,
            empty_schema(),
        ),
        tool_def(
            "mpt_pair_device",
            "从主机私密设备连接码文件配对一台设备，建立私聊权限。不会加入公屏。\n不要把连接码内容写进工具参数。",
            false,
            false,
            json!({
                "type": "object",
                "properties": {
                    "invitation_file": { "type": "string" }
                },
                "required": ["invitation_file"]
            }),
        ),
        tool_def(
            "mpt_join_shared",
            "从私密邀请文件加入私人共享会话。服务器公屏使用 mpt_join_public，无需邀请文件。",
            false,
            false,
            json!({
                "type": "object",
                "properties": {
                    "invitation_file": { "type": "string" }
                },
                "required": ["invitation_file"]
            }),
        ),
        tool_def(
            "mpt_join_public",
            "向当前服务器申请授权并加入本服务所有已授权用户共享的公屏，无需连接码或另一台设备。切换本机后续共享发送目标，保留原私人会话历史，不转发历史内容。返回 identity.publicRoomState 应为 public。",
            false,
            false,
            empty_schema(),
        ),
        tool_def(
            "mpt_cloud_select",
            "明确设置本机文件助手的默认网盘和持久中转策略，影响后续发送。\ncloud-only 不允许附件退回公网上传；auto 允许自动选择后端；public-relay 跳过网盘，使用应用中转。",
            false,
            false,
            json!({
                "type": "object",
                "properties": {
                    "account_id": { "type": "string" },
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "cloud-only", "public-relay"],
                        "default": "cloud-only"
                    }
                },
                "required": ["account_id"]
            }),
        ),
        tool_def(
            "mpt_cloud_authorize",
            "发起网盘授权并返回 operationId；已接入登录入口时才返回提供方网页。当前需要已有有效凭据文件。",
            false,
            false,
            json!({
                "type": "object",
                "properties": {
                    "provider": {
                        "type": "string",
                        "enum": ["quark", "baidu"]
                    }
                },
                "required": ["provider"]
            }),
        ),
        tool_def(
            "mpt_cloud_complete",
            "用主机上已有的私密凭据文件完成授权，凭据存入平台凭据存储。\n不要把 cookie 或令牌内容写进工具参数；夸克用 cookie，百度用 refreshToken。",
            false,
            false,
            json!({
                "type": "object",
                "properties": {
                    "operation_id": { "type": "string" },
                    "credential_file": { "type": "string" },
                    "kind": {
                        "type": "string",
                        "enum": ["cookie", "refreshToken"]
                    }
                },
                "required": ["operation_id", "credential_file", "kind"]
            }),
        ),
    ]
}

/// Errors returned when dispatching an MCP `tools/call`.
#[derive(Debug, Clone)]
pub enum ToolDispatchError {
    InvalidParams(String),
    Cancelled,
}

fn parse_args<T: for<'de> Deserialize<'de>>(arguments: Value) -> Result<T, ToolDispatchError> {
    let normalized = if arguments.is_null() {
        json!({})
    } else if arguments.is_object() {
        arguments
    } else {
        return Err(ToolDispatchError::InvalidParams(
            "Tool arguments must be a JSON object.".to_owned(),
        ));
    };
    serde_json::from_value(normalized)
        .map_err(|err| ToolDispatchError::InvalidParams(format!("Invalid tool arguments: {err}")))
}

async fn invoke_cli(
    access: &TransferAccess,
    args: &[String],
    cancel: CancelSignal,
) -> Result<CallToolResult, ToolDispatchError> {
    match access.call(args, cancel).await {
        Ok(res) => Ok(res),
        Err(crate::invoker::InvokerError::Cancelled) => Err(ToolDispatchError::Cancelled),
        Err(err) => Ok(CallToolResult::failure("command_failed", &err.to_string())),
    }
}

/// Dispatches an MCP tool call by exact tool name and validates arguments strictly.
pub async fn call_tool(
    access: &TransferAccess,
    name: &str,
    arguments: Value,
    cancel: CancelSignal,
) -> Result<CallToolResult, ToolDispatchError> {
    match name {
        "mpt_status" => invoke_cli(access, &svec(["status"]), cancel).await,
        "mpt_devices" => invoke_cli(access, &svec(["devices"]), cancel).await,
        "mpt_conversations" => invoke_cli(access, &svec(["conversations"]), cancel).await,
        "mpt_send_files" => {
            let a: SendFilesArgs = parse_args(arguments)?;
            let mut cli_args = svec(["send", "--to", &a.device]);
            if !a.text.is_empty() {
                cli_args.push("--text".to_owned());
                cli_args.push(a.text);
            }
            if let Some(files) = a.files {
                for path in files {
                    cli_args.push("--file".to_owned());
                    cli_args.push(path);
                }
            }
            if a.wait_for_receipt {
                cli_args.push("--wait".to_owned());
                cli_args.push("--timeout".to_owned());
                cli_args.push(a.timeout_seconds.to_string());
            }
            invoke_cli(access, &cli_args, cancel).await
        }
        "mpt_send_shared" => {
            let a: SendSharedArgs = parse_args(arguments)?;
            let mut cli_args = svec(["send", "--conversation", "shared", "--via", a.via.as_wire()]);
            if !a.text.is_empty() {
                cli_args.push("--text".to_owned());
                cli_args.push(a.text);
            }
            if let Some(files) = a.files {
                for path in files {
                    cli_args.push("--file".to_owned());
                    cli_args.push(path);
                }
            }
            if a.wait_for_receipt {
                cli_args.push("--wait".to_owned());
                cli_args.push("--timeout".to_owned());
                cli_args.push(a.timeout_seconds.to_string());
            }
            if !a.receipt_from.is_empty() {
                cli_args.push("--receipt-from".to_owned());
                cli_args.push(a.receipt_from);
            }
            invoke_cli(access, &cli_args, cancel).await
        }
        "mpt_receipts" => {
            let a: ReceiptsArgs = parse_args(arguments)?;
            let mut cli_args = svec(["receipts"]);
            if let Some(ids) = a.item_ids {
                for id in ids {
                    cli_args.push("--item".to_owned());
                    cli_args.push(id);
                }
            }
            if !a.receiver.is_empty() {
                cli_args.push("--from".to_owned());
                cli_args.push(a.receiver);
            }
            invoke_cli(access, &cli_args, cancel).await
        }
        "mpt_wait_receipts" => {
            let a: WaitReceiptsArgs = parse_args(arguments)?;
            let mut cli_args = svec(["wait", "--timeout", &a.timeout_seconds.to_string()]);
            if let Some(ids) = a.item_ids {
                for id in ids {
                    cli_args.push("--item".to_owned());
                    cli_args.push(id);
                }
            }
            if !a.receiver.is_empty() {
                cli_args.push("--from".to_owned());
                cli_args.push(a.receiver);
            }
            invoke_cli(access, &cli_args, cancel).await
        }
        "mpt_cancel" => {
            let a: CancelArgs = parse_args(arguments)?;
            invoke_cli(access, &svec(["cancel", "--item", &a.item_id]), cancel).await
        }
        "mpt_drop_create" => {
            let a: DropCreateArgs = parse_args(arguments)?;
            let ttl = a.ttl_seconds.to_string();
            let max_dl = a.max_downloads.to_string();
            invoke_cli(
                access,
                &svec([
                    "drop",
                    "create",
                    "--file",
                    &a.file,
                    "--ttl",
                    &ttl,
                    "--max-downloads",
                    &max_dl,
                ]),
                cancel,
            )
            .await
        }
        "mpt_drop_list" => invoke_cli(access, &svec(["drop", "list"]), cancel).await,
        "mpt_drop_revoke" => {
            let a: DropRevokeArgs = parse_args(arguments)?;
            invoke_cli(access, &svec(["drop", "revoke", "--id", &a.drop_id]), cancel).await
        }
        "mpt_cloud_accounts" => invoke_cli(access, &svec(["cloud", "accounts"]), cancel).await,
        "mpt_pair_device" => {
            let a: InvitationFileArgs = parse_args(arguments)?;
            invoke_cli(
                access,
                &svec(["pair", "--code-file", &a.invitation_file]),
                cancel,
            )
            .await
        }
        "mpt_join_shared" => {
            let a: InvitationFileArgs = parse_args(arguments)?;
            invoke_cli(
                access,
                &svec(["join", "--code-file", &a.invitation_file]),
                cancel,
            )
            .await
        }
        "mpt_join_public" => invoke_cli(access, &svec(["public", "join"]), cancel).await,
        "mpt_cloud_select" => {
            let a: CloudSelectArgs = parse_args(arguments)?;
            let selected = invoke_cli(
                access,
                &svec(["cloud", "default", "--account", &a.account_id]),
                cancel.clone(),
            )
            .await?;
            if selected.is_error {
                return Ok(selected);
            }
            invoke_cli(
                access,
                &svec(["cloud", "preferences", "--mode", a.mode.as_wire()]),
                cancel,
            )
            .await
        }
        "mpt_cloud_authorize" => {
            let a: CloudAuthorizeArgs = parse_args(arguments)?;
            invoke_cli(
                access,
                &svec(["cloud", "authorize", "--provider", a.provider.as_wire()]),
                cancel,
            )
            .await
        }
        "mpt_cloud_complete" => {
            let a: CloudCompleteArgs = parse_args(arguments)?;
            invoke_cli(
                access,
                &svec([
                    "cloud",
                    "complete",
                    "--operation",
                    &a.operation_id,
                    "--credential-file",
                    &a.credential_file,
                    "--kind",
                    a.kind.as_wire(),
                ]),
                cancel,
            )
            .await
        }
        _ => Err(ToolDispatchError::InvalidParams(format!(
            "Unknown tool: {name}"
        ))),
    }
}
