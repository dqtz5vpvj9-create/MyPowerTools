use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::assistant::AUTOMATIC_DOWNLOAD_LIMIT;
use crate::authorization::ReceiveAuthorization;
use crate::encoding::{constant_time_eq, new_uuid_n, now_rfc3339};
use crate::files::{
    DIRECT_TRANSFER_IDLE_TIMEOUT, commit_file, copy_exact_with_idle, is_private_direct_address,
    partial_path, require_private_direct_address, sweep_partials, validate_device_id,
    validate_file_name,
};
use crate::hooks::BoxFuture;

pub const FILE_VERSION: i32 = 1;
pub const PROBE_VERSION: i32 = 2;
pub const HELLO_VERSION: i32 = 3;
pub const ITEM_VERSION: i32 = 3;

pub const HELLO_KIND: &str = "hello";
pub const ITEM_KIND: &str = "item";
pub const RECEIPT_KIND: &str = "receipt";
pub const TEXT_ITEM: &str = "text";
pub const IMAGE_ITEM: &str = "image";
pub const FILE_ITEM: &str = "file";
pub const DELIVERED_STATE: &str = "delivered";
pub const PENDING_STATE: &str = "pending";

pub const MAX_FRAME_BYTES: usize = 256 * 1024;
pub const MAX_CONCURRENT_CONNECTIONS: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    pub version: i32,
    pub token: String,
    pub name: String,
    pub size: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reply {
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeReply {
    pub ok: bool,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerProbeResult {
    pub reachable: bool,
    pub verified: bool,
    pub device_id: String,
    pub name: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloRequest {
    pub version: i32,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloReply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default)]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Superset of v1 offer, v2 probe, v3 hello and v3 assistant item frames.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFrame {
    pub version: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub size: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemReply {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ReceivedItem {
    pub item_id: String,
    pub conversation_id: String,
    pub device_id: String,
    pub sender_name: String,
    pub item_kind: String,
    pub text: Option<String>,
    pub name: Option<String>,
    pub path: Option<String>,
    pub size: i64,
    pub at: String,
    pub target_device_id: Option<String>,
    pub scope: Option<String>,
}

pub async fn write_json_frame<W, T>(stream: &mut W, value: &T) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_FRAME_BYTES {
        bail!("传输握手帧过大。");
    }
    let header = (bytes.len() as u32).to_be_bytes();
    stream.write_all(&header).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}

pub async fn read_json_frame<R, T>(stream: &mut R) -> anyhow::Result<T>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    let raw_len = i32::from_be_bytes(header);
    if !(2..=(MAX_FRAME_BYTES as i32)).contains(&raw_len) {
        bail!("无效的传输握手。");
    }
    let mut data = vec![0u8; raw_len as usize];
    stream.read_exact(&mut data).await?;
    serde_json::from_slice(&data).context("传输握手为空或无效。")
}

pub async fn send_file<F>(
    address: &str,
    port: u16,
    pairing_token: &str,
    path: &Path,
    device_id: &str,
    cancel: CancellationToken,
    mut on_progress: F,
) -> anyhow::Result<String>
where
    F: FnMut(u64, u64),
{
    let ip: IpAddr = address.parse().context("对方地址格式无效。")?;
    require_private_direct_address(ip)?;
    let raw_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let name = validate_file_name(raw_name)?;
    let mut input = tokio::fs::File::open(path).await?;
    let size = input.metadata().await?.len();

    let mut stream = tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(SocketAddr::new(ip, port))) => {
            res.map_err(|_| anyhow::anyhow!("连接对端超时。"))??
        }
    };
    let _ = stream.set_nodelay(true);

    let offer = Offer {
        version: FILE_VERSION,
        token: pairing_token.to_string(),
        name,
        size: size as i64,
        device_id: if device_id.is_empty() {
            None
        } else {
            Some(device_id.to_string())
        },
    };

    tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(DIRECT_TRANSFER_IDLE_TIMEOUT, write_json_frame(&mut stream, &offer)) => {
            res.map_err(|_| anyhow::anyhow!("发送握手超时。"))??;
        }
    }

    let admitted: Reply = tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(DIRECT_TRANSFER_IDLE_TIMEOUT, read_json_frame(&mut stream)) => {
            res.map_err(|_| anyhow::anyhow!("等待接收确认超时。"))??
        }
    };
    if !admitted.ok {
        bail!("{}", admitted.message);
    }

    tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = copy_exact_with_idle(&mut input, &mut stream, size, DIRECT_TRANSFER_IDLE_TIMEOUT, &mut on_progress) => {
            res?;
        }
    }
    stream.flush().await?;

    let finished: Reply = tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(DIRECT_TRANSFER_IDLE_TIMEOUT, read_json_frame(&mut stream)) => {
            res.map_err(|_| anyhow::anyhow!("等待接收完成确认超时。"))??
        }
    };
    if !finished.ok {
        bail!("{}", finished.message);
    }
    Ok(finished.message)
}

pub async fn probe_peer(
    address: &str,
    port: u16,
    pairing_token: &str,
    expected_device_id: &str,
    local_device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> anyhow::Result<PeerProbeResult> {
    let ip: IpAddr = address.parse().context("对方地址格式无效。")?;
    require_private_direct_address(ip)?;

    let exchange = async {
        let mut stream = TcpStream::connect(SocketAddr::new(ip, port)).await?;
        let _ = stream.set_nodelay(true);
        let offer = Offer {
            version: PROBE_VERSION,
            token: pairing_token.to_string(),
            name: String::new(),
            size: 0,
            device_id: Some(local_device_id.to_string()),
        };
        write_json_frame(&mut stream, &offer).await?;
        let reply: ProbeReply = read_json_frame(&mut stream).await?;
        let verified = reply.ok && reply.device_id.as_deref() == Some(expected_device_id);
        let message = if verified {
            "对方接收服务已应答。".to_string()
        } else if reply.ok {
            "端点有应答，但不是记录的设备；请重新导入对方连接码。".to_string()
        } else {
            reply
                .message
                .clone()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| "对方拒绝了检查，连接密钥可能已失效。".to_string())
        };
        Ok::<PeerProbeResult, anyhow::Error>(PeerProbeResult {
            reachable: true,
            verified,
            device_id: reply.device_id.unwrap_or_default(),
            name: reply.name.unwrap_or_default(),
            message,
        })
    };

    tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(timeout, exchange) => match res {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(err)) => {
                let is_io = err.downcast_ref::<std::io::Error>().is_some();
                if is_io && format!("{err}").to_ascii_lowercase().contains("connection refused") {
                    Ok(PeerProbeResult {
                        reachable: false,
                        verified: false,
                        device_id: String::new(),
                        name: String::new(),
                        message: "无法连接对方地址；对方可能未开启接收，或不在同一网络。".to_string(),
                    })
                } else {
                    Ok(PeerProbeResult {
                        reachable: false,
                        verified: false,
                        device_id: String::new(),
                        name: String::new(),
                        message: format!("对方没有返回可识别的 MPT 应答：{err}"),
                    })
                }
            }
            Err(_) => Ok(PeerProbeResult {
                reachable: false,
                verified: false,
                device_id: String::new(),
                name: String::new(),
                message: format!("对方在 {:.0} 秒内没有完成连接与应答。", timeout.as_secs_f64()),
            }),
        }
    }
}

pub async fn send_item<F, S>(
    address: &str,
    port: u16,
    frame: &WireFrame,
    payload_path: Option<&Path>,
    budget: Duration,
    connect_budget: Duration,
    cancel: CancellationToken,
    mut on_progress: F,
    mut on_payload_selected: S,
) -> anyhow::Result<ItemReply>
where
    F: FnMut(u64, u64),
    S: FnMut() -> BoxFuture<'static, ()>,
{
    let ip: IpAddr = address.parse().context("对方地址格式无效。")?;
    require_private_direct_address(ip)?;
    let addr = SocketAddr::new(ip, port);

    let effective_connect = connect_budget.min(budget);
    let mut stream = tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(effective_connect, TcpStream::connect(addr)) => {
            res.map_err(|_| anyhow::anyhow!("连接对端超时。"))??
        }
    };
    let _ = stream.set_nodelay(true);

    tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(budget, write_json_frame(&mut stream, frame)) => {
            res.map_err(|_| anyhow::anyhow!("发送消息超时。"))??;
        }
    }

    let admitted: ItemReply = tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(budget, read_json_frame(&mut stream)) => {
            res.map_err(|_| anyhow::anyhow!("等待接收方应答超时。"))??
        }
    };

    if !admitted.ok || admitted.pending {
        return Ok(admitted);
    }
    if admitted.state.as_deref() == Some(DELIVERED_STATE) {
        return Ok(admitted);
    }

    let is_text = frame.item_kind.as_deref() == Some(TEXT_ITEM);
    if !is_text {
        on_payload_selected().await;
    }

    if frame.size == 0 || payload_path.is_none() {
        if is_text {
            return Ok(admitted);
        }
        let final_reply: ItemReply = tokio::select! {
            _ = cancel.cancelled() => bail!("操作已取消。"),
            res = tokio::time::timeout(budget, read_json_frame(&mut stream)) => {
                res.map_err(|_| anyhow::anyhow!("等待保存确认超时。"))??
            }
        };
        return Ok(final_reply);
    }

    let mut input = tokio::fs::File::open(payload_path.unwrap()).await?;
    let expected = input.metadata().await?.len();
    tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = copy_exact_with_idle(&mut input, &mut stream, expected, budget, &mut on_progress) => {
            res?;
        }
    }
    stream.flush().await?;

    let final_reply: ItemReply = tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(budget, read_json_frame(&mut stream)) => {
            res.map_err(|_| anyhow::anyhow!("等待保存确认超时。"))??
        }
    };
    Ok(final_reply)
}

#[derive(Clone, Default)]
pub struct ReceiverCallbacks {
    pub on_change: Option<Arc<dyn Fn(&str, i64, i64, &str, &str, &str) + Send + Sync>>,
    pub publish: Option<Arc<dyn Fn(PathBuf, CancellationToken) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>>,
    pub is_trusted: Option<
        Arc<
            dyn Fn(String, String, String, String, CancellationToken) -> BoxFuture<'static, bool>
                + Send
                + Sync,
        >,
    >,
    pub requires_download_consent:
        Option<Arc<dyn Fn(String, CancellationToken) -> BoxFuture<'static, bool> + Send + Sync>>,
    pub is_duplicate:
        Option<Arc<dyn Fn(String, CancellationToken) -> BoxFuture<'static, bool> + Send + Sync>>,
    pub on_item:
        Option<Arc<dyn Fn(ReceivedItem, CancellationToken) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>>,
}

pub struct ReceiverConfig {
    pub address: String,
    pub port: u16,
    pub token: String,
    pub directory: PathBuf,
    pub maximum_bytes: u64,
    pub sweep_partials: bool,
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub authorization: Option<ReceiveAuthorization>,
    pub callbacks: ReceiverCallbacks,
}

struct ReceiverShared {
    directory: PathBuf,
    token: String,
    maximum_bytes: u64,
    device_id: String,
    device_name: String,
    platform: String,
    local_addr: SocketAddr,
    authorization: Option<ReceiveAuthorization>,
    callbacks: ReceiverCallbacks,
    transfers: Semaphore,
    connections: Arc<Semaphore>,
    fault: StdMutex<Option<String>>,
}

impl ReceiverShared {
    fn emit(&self, name: &str, done: i64, total: i64, state: &str, message: &str, sender: &str) {
        if let Some(ref cb) = self.callbacks.on_change {
            cb(name, done, total, state, message, sender);
        }
    }
}

pub struct DirectReceiver {
    port: u16,
    cancel: CancellationToken,
    shared: Arc<ReceiverShared>,
    accept_task: MutexHandle,
}

struct MutexHandle(tokio::sync::Mutex<Option<JoinHandle<()>>>);

impl DirectReceiver {
    pub fn start(
        config: ReceiverConfig,
        existing_listener: Option<TcpListener>,
    ) -> anyhow::Result<Self> {
        let ip: IpAddr = config.address.parse().context("监听地址无效。")?;
        require_private_direct_address(ip)?;
        if config.token.len() < 24 {
            bail!("接收密钥至少需要 24 个字符。");
        }
        std::fs::create_dir_all(&config.directory)?;
        if config.sweep_partials {
            sweep_partials(&config.directory);
        }

        let listener = match existing_listener {
            Some(l) => l,
            None => {
                let std_listener = std::net::TcpListener::bind(SocketAddr::new(ip, config.port))
                    .with_context(|| format!("无法监听直传端口 {ip}:{}", config.port))?;
                std_listener.set_nonblocking(true)?;
                TcpListener::from_std(std_listener)?
            }
        };
        let local_addr = listener.local_addr()?;
        let port = local_addr.port();
        let cancel = CancellationToken::new();

        let shared = Arc::new(ReceiverShared {
            directory: config.directory,
            token: config.token,
            maximum_bytes: config.maximum_bytes,
            device_id: config.device_id,
            device_name: config.device_name,
            platform: config.platform,
            local_addr,
            authorization: config.authorization,
            callbacks: config.callbacks,
            transfers: Semaphore::new(1),
            connections: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
            fault: StdMutex::new(None),
        });

        let task_shared = Arc::clone(&shared);
        let task_cancel = cancel.clone();
        let accept_task = tokio::spawn(async move {
            run_accept_loop(listener, task_shared, task_cancel).await;
        });

        Ok(Self {
            port,
            cancel,
            shared,
            accept_task: MutexHandle(tokio::sync::Mutex::new(Some(accept_task))),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn fault(&self) -> Option<String> {
        self.shared
            .fault
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_finished(&self) -> bool {
        self.cancel.is_cancelled() || self.fault().is_some()
    }

    pub async fn stop(&self) {
        self.cancel.cancel();
        let handle = self.accept_task.0.lock().await.take();
        if let Some(h) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
        }
        // Drain in-flight connections so partial files are removed before stop returns.
        let conns = Arc::clone(&self.shared.connections);
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            conns.acquire_many(MAX_CONCURRENT_CONNECTIONS as u32),
        )
        .await;
    }
}

async fn run_accept_loop(
    listener: TcpListener,
    shared: Arc<ReceiverShared>,
    cancel: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => return,
            res = listener.accept() => res,
        };
        let (stream, remote_addr) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                if !cancel.is_cancelled() {
                    let mut guard = shared.fault.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(err.to_string());
                }
                return;
            }
        };
        if !is_private_direct_address(remote_addr.ip()) {
            drop(stream);
            continue;
        }
        let permit = tokio::select! {
            _ = cancel.cancelled() => return,
            res = Arc::clone(&shared.connections).acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => return,
            }
        };
        let conn_shared = Arc::clone(&shared);
        let conn_cancel = cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = handle_connection(stream, remote_addr, conn_shared, conn_cancel).await;
        });
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    remote_addr: SocketAddr,
    shared: Arc<ReceiverShared>,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let _ = stream.set_nodelay(true);
    let handshake = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = write_reply_short(&mut stream, false, "接收已停止或超时。").await;
            return Ok(());
        }
        res = tokio::time::timeout(Duration::from_secs(15), read_json_frame::<_, WireFrame>(&mut stream)) => res,
    };

    let frame = match handshake {
        Ok(Ok(f)) => f,
        Ok(Err(err)) => {
            let _ = write_reply_short(&mut stream, false, &err.to_string()).await;
            return Ok(());
        }
        Err(_) => {
            let _ = write_reply_short(&mut stream, false, "接收已停止或超时。").await;
            return Ok(());
        }
    };

    // v3 identity hello is answered before any credential check.
    if frame.version == HELLO_VERSION && frame.kind.as_deref() == Some(HELLO_KIND) {
        let reply = HelloReply {
            ok: true,
            device_id: Some(shared.device_id.clone()),
            name: Some(shared.device_name.clone()),
            address: Some(shared.local_addr.ip().to_string()),
            port: shared.local_addr.port(),
            platform: Some(shared.platform.clone()),
            message: None,
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), write_json_frame(&mut stream, &reply)).await;
        return Ok(());
    }

    if frame.version == ITEM_VERSION && frame.kind.as_deref() == Some(ITEM_KIND) {
        receive_item(&mut stream, frame, remote_addr, &shared, &cancel).await;
        return Ok(());
    }

    let key_matches = constant_time_eq(
        frame.token.as_deref().unwrap_or("").as_bytes(),
        shared.token.as_bytes(),
    );

    if frame.version == PROBE_VERSION {
        let reply = if key_matches {
            ProbeReply {
                ok: true,
                device_id: Some(shared.device_id.clone()),
                name: Some(shared.device_name.clone()),
                message: Some("接收服务已应答。".to_string()),
            }
        } else {
            ProbeReply {
                ok: false,
                device_id: Some(String::new()),
                name: Some(String::new()),
                message: Some("接收密钥不正确。".to_string()),
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), write_json_frame(&mut stream, &reply)).await;
        return Ok(());
    }

    if frame.version != FILE_VERSION || !key_matches {
        shared.emit("来件", 0, 0, "failed", "", "");
        let _ = write_reply_short(&mut stream, false, "接收密钥不正确，或协议版本不兼容。").await;
        return Ok(());
    }

    let sender = frame.device_id.clone().unwrap_or_default();
    let raw_name = frame
        .name
        .as_deref()
        .filter(|n| !n.is_empty())
        .unwrap_or("来件");
    let name = match validate_file_name(raw_name) {
        Ok(n) => n,
        Err(err) => {
            shared.emit("来件", 0, 0, "failed", "", &sender);
            let _ = write_reply_short(&mut stream, false, &err.to_string()).await;
            return Ok(());
        }
    };
    if frame.size < 0 || (frame.size as u64) > shared.maximum_bytes {
        shared.emit(&name, 0, 0, "failed", "", &sender);
        let _ = write_reply_short(&mut stream, false, "文件超过接收大小限制。").await;
        return Ok(());
    }
    let size = frame.size as u64;

    if size > AUTOMATIC_DOWNLOAD_LIMIT {
        let Some(ref auth) = shared.authorization else {
            shared.emit(&name, 0, 0, "failed", "", &sender);
            let _ = write_reply_short(&mut stream, false, "大于 15 MB 的文件需要接收方手动确认，请使用文件助手发送。").await;
            return Ok(());
        };
        let endpoint = remote_addr.ip().to_string();
        let req_id_item = new_uuid_n().unwrap_or_else(|_| "large".to_string());
        let req = auth.request(
            &sender,
            &endpoint,
            &sender,
            vec![name.clone()],
            &endpoint,
            None,
            &[req_id_item],
        );
        shared.emit("大文件接收请求", 0, frame.size, "pending", "", "");
        if !auth.wait(&req.request_id, &cancel).await {
            let _ = write_reply_short(&mut stream, false, "接收方尚未确认下载大文件。").await;
            return Ok(());
        }
    }

    let _transfer_guard = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = write_reply_short(&mut stream, false, "接收已停止或超时。").await;
            return Ok(());
        }
        res = shared.transfers.acquire() => match res {
            Ok(g) => g,
            Err(_) => return Ok(()),
        }
    };

    let Ok(temp) = partial_path(&shared.directory) else {
        let _ = write_reply_short(&mut stream, false, "无法创建临时文件。").await;
        return Ok(());
    };

    let result: anyhow::Result<PathBuf> = async {
        let mut output = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .await?;
        write_json_frame(
            &mut stream,
            &Reply {
                ok: true,
                message: "ready".to_string(),
            },
        )
        .await?;
        shared.emit(&name, 0, frame.size, "receiving", "", "");

        let copy_res = tokio::select! {
            _ = cancel.cancelled() => bail!("__CANCELLED__"),
            res = copy_exact_with_idle(
                &mut stream,
                &mut output,
                size,
                DIRECT_TRANSFER_IDLE_TIMEOUT,
                |done, total| {
                    shared.emit(&name, done as i64, total as i64, "receiving", "", "");
                },
            ) => res,
        };
        copy_res?;
        output.flush().await?;
        let _ = output.sync_all().await;
        drop(output);
        commit_file(&temp, &shared.directory, &name)
    }
    .await;

    let saved = match result {
        Ok(path) => path,
        Err(err) => {
            let _ = std::fs::remove_file(&temp);
            let msg = err.to_string();
            let cancelled = msg == "__CANCELLED__" || cancel.is_cancelled();
            let state = if cancelled { "cancelled" } else { "failed" };
            let text = if cancelled {
                "接收已停止或超时。"
            } else {
                msg.as_str()
            };
            shared.emit(&name, 0, 0, state, "", &sender);
            let _ = write_reply_short(&mut stream, false, text).await;
            return Ok(());
        }
    };

    let saved_name = saved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&name)
        .to_string();

    if let Some(ref publish_cb) = shared.callbacks.publish {
        let publish_res = publish_cb(saved.clone(), cancel.clone()).await;
        if let Err(err) = publish_res {
            let msg = format!(
                "文件已保存到收件文件夹，但发布到系统下载目录失败：{err} 请重试发送或重新开启接收以重试发布。"
            );
            shared.emit(&saved_name, frame.size, frame.size, "failed", &msg, &sender);
            let _ = write_reply_short(&mut stream, false, &msg).await;
            return Ok(());
        }
    }

    shared.emit(&saved_name, frame.size, frame.size, "received", "", &sender);
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        write_json_frame(
            &mut stream,
            &Reply {
                ok: true,
                message: saved_name,
            },
        ),
    )
    .await;
    Ok(())
}

async fn receive_item(
    stream: &mut TcpStream,
    frame: WireFrame,
    remote_addr: SocketAddr,
    shared: &Arc<ReceiverShared>,
    cancel: &CancellationToken,
) {
    let endpoint = remote_addr.ip().to_string();
    let mut temp: Option<PathBuf> = None;
    let mut display_name = "来件".to_string();

    let res: anyhow::Result<()> = async {
        let device_id = frame.device_id.clone().unwrap_or_default();
        let item_id = frame.item_id.clone().unwrap_or_default();
        if device_id.is_empty() || item_id.is_empty() {
            bail!("来件缺少设备或条目标识。");
        }
        validate_device_id(&device_id)?;
        match frame.scope.as_deref() {
            None | Some("shared") | Some("device") => {}
            _ => bail!("消息作用域无效。"),
        }
        if frame.scope.as_deref() == Some("device")
            && frame
                .target_device_id
                .as_deref()
                .is_none_or(|t| t.is_empty())
        {
            bail!("私聊消息缺少接收设备。");
        }
        if frame.scope.as_deref() == Some("shared")
            && frame
                .target_device_id
                .as_deref()
                .is_some_and(|t| !t.is_empty())
        {
            bail!("共享消息不应指定私聊设备。");
        }
        let item_kind = frame
            .item_kind
            .as_deref()
            .filter(|k| !k.is_empty())
            .unwrap_or(FILE_ITEM)
            .to_string();
        if !matches!(item_kind.as_str(), TEXT_ITEM | IMAGE_ITEM | FILE_ITEM) {
            bail!("来件类型不受支持。");
        }
        if let Some(ref target) = frame.target_device_id {
            if !target.is_empty() && target != &shared.device_id {
                bail!("这条内容是发给另一台设备的。");
            }
        }
        if frame.size < 0 || (frame.size as u64) > shared.maximum_bytes {
            bail!("文件超过接收大小限制。");
        }
        let text = frame.text.clone().unwrap_or_default();
        if item_kind == TEXT_ITEM {
            let char_len = text.chars().count();
            if char_len == 0
                || char_len > 8192
                || text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            {
                bail!("文本内容无效。");
            }
        } else {
            if !text.is_empty() {
                bail!("附件不能携带文本内容。");
            }
            let offered = frame
                .name
                .as_deref()
                .filter(|n| !n.is_empty())
                .unwrap_or("来件");
            display_name = validate_file_name(offered)?;
        }

        let advertised = match frame.address.as_deref() {
            Some(a) if a.parse::<IpAddr>().is_ok_and(is_private_direct_address) => a.to_string(),
            _ => endpoint.clone(),
        };
        let presented_token = frame.token.clone().unwrap_or_default();
        let sender_name = frame.sender_name.clone().unwrap_or_default();

        let mut trusted = constant_time_eq(shared.token.as_bytes(), presented_token.as_bytes());
        if !trusted {
            if let Some(ref cb) = shared.callbacks.is_trusted {
                trusted = cb(
                    presented_token.clone(),
                    device_id.clone(),
                    advertised.clone(),
                    sender_name.clone(),
                    cancel.clone(),
                )
                .await;
            }
        }

        let mut needs_consent = !trusted;
        if !needs_consent && item_kind != TEXT_ITEM {
            if (frame.size as u64) > AUTOMATIC_DOWNLOAD_LIMIT {
                needs_consent = true;
            } else if let Some(ref cb) = shared.callbacks.requires_download_consent {
                needs_consent = cb(item_id.clone(), cancel.clone()).await;
            }
        }

        if needs_consent {
            let approved = shared
                .authorization
                .as_ref()
                .is_some_and(|a| a.is_approved(&device_id, &endpoint, &item_id));
            if !approved {
                let Some(ref auth) = shared.authorization else {
                    bail!("这台设备尚未加入你的会话。");
                };
                if auth.decision(&device_id, &endpoint, &item_id) == Some(false) {
                    bail!("对方已拒绝过这条内容的接收请求。");
                }
                let shown_sender = safe_display_name(Some(&sender_name), &device_id);
                let shown_item = if item_kind == TEXT_ITEM {
                    safe_display_name(Some(&text), "内容")
                } else {
                    safe_display_name(frame.name.as_deref(), "内容")
                };
                let req = auth.request(
                    &device_id,
                    &endpoint,
                    &shown_sender,
                    vec![shown_item],
                    &advertised,
                    if presented_token.is_empty() {
                        None
                    } else {
                        Some(presented_token)
                    },
                    &[item_id.clone()],
                );
                shared.emit("接收请求", 0, 0, "pending", "", "");
                if !auth.wait(&req.request_id, cancel).await {
                    bail!("对方没有在限时内确认接收。");
                }
            }
        }

        if let Some(ref dup_cb) = shared.callbacks.is_duplicate {
            if dup_cb(item_id.clone(), cancel.clone()).await {
                write_json_frame(
                    stream,
                    &ItemReply {
                        ok: true,
                        message: "已保存（重复请求已忽略）。".to_string(),
                        pending: false,
                        request_id: None,
                        state: Some(DELIVERED_STATE.to_string()),
                        name: frame.name.clone(),
                    },
                )
                .await?;
                return Ok(());
            }
        }

        let mut saved_path: Option<PathBuf> = None;
        if item_kind != TEXT_ITEM {
            let _transfer_guard = tokio::select! {
                _ = cancel.cancelled() => bail!("接收已停止或超时。"),
                res = shared.transfers.acquire() => res.map_err(|_| anyhow::anyhow!("接收已停止。"))?,
            };
            let t = partial_path(&shared.directory)?;
            temp = Some(t.clone());
            let mut output = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&t)
                .await?;
            write_json_frame(
                stream,
                &ItemReply {
                    ok: true,
                    message: "ready".to_string(),
                    pending: false,
                    request_id: None,
                    state: None,
                    name: None,
                },
            )
            .await?;
            if frame.size > 0 {
                shared.emit(&display_name, 0, frame.size, "receiving", "", "");
                tokio::select! {
                    _ = cancel.cancelled() => bail!("接收已停止或超时。"),
                    res = copy_exact_with_idle(
                        stream,
                        &mut output,
                        frame.size as u64,
                        DIRECT_TRANSFER_IDLE_TIMEOUT,
                        |done, total| {
                            shared.emit(&display_name, done as i64, total as i64, "receiving", "", "");
                        },
                    ) => res?,
                }
            }
            output.flush().await?;
            let _ = output.sync_all().await;
            drop(output);
            let committed = commit_file(&t, &shared.directory, &display_name)?;
            temp = None;
            saved_path = Some(committed);
        }

        if let Some(ref on_item) = shared.callbacks.on_item {
            let received = ReceivedItem {
                item_id: item_id.clone(),
                conversation_id: frame.conversation_id.clone().unwrap_or_default(),
                device_id: device_id.clone(),
                sender_name: safe_display_name(Some(&sender_name), &device_id),
                item_kind: item_kind.clone(),
                text: if item_kind == TEXT_ITEM {
                    Some(text)
                } else {
                    None
                },
                name: frame.name.clone(),
                path: saved_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string()),
                size: frame.size,
                at: now_rfc3339(),
                target_device_id: frame.target_device_id.clone(),
                scope: frame.scope.clone(),
            };
            on_item(received, cancel.clone()).await?;
        }

        let final_name = match saved_path {
            Some(ref p) => p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&display_name)
                .to_string(),
            None => safe_display_name(frame.name.as_deref(), "内容"),
        };
        shared.emit(&final_name, frame.size, frame.size, "received", "", &device_id);
        write_json_frame(
            stream,
            &ItemReply {
                ok: true,
                message: final_name.clone(),
                pending: false,
                request_id: None,
                state: Some(DELIVERED_STATE.to_string()),
                name: Some(final_name),
            },
        )
        .await?;
        Ok(())
    }
    .await;

    if let Some(t) = temp {
        let _ = std::fs::remove_file(t);
    }

    if let Err(err) = res {
        let state = if cancel.is_cancelled() {
            "cancelled"
        } else {
            "failed"
        };
        shared.emit(&display_name, 0, 0, state, "", "");
        let reply = ItemReply {
            ok: false,
            message: if cancel.is_cancelled() {
                "接收已停止或超时。".to_string()
            } else {
                err.to_string()
            },
            pending: false,
            request_id: None,
            state: None,
            name: None,
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), write_json_frame(stream, &reply)).await;
    }
}

fn safe_display_name(value: Option<&str>, fallback: &str) -> String {
    match value {
        Some(v) if !v.is_empty() && v.chars().count() <= 100 && !v.chars().any(char::is_control) => {
            v.to_string()
        }
        _ => fallback.to_string(),
    }
}

async fn write_reply_short(stream: &mut TcpStream, ok: bool, message: &str) -> anyhow::Result<()> {
    let reply = Reply {
        ok,
        message: message.to_string(),
    };
    tokio::time::timeout(Duration::from_secs(2), write_json_frame(stream, &reply))
        .await
        .map_err(|_| anyhow::anyhow!("reply timeout"))?
}
