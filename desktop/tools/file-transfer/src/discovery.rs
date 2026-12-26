use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::bail;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::encoding::{is_hex_str, random_hex};
use crate::files::{PORT as FILE_PORT, is_private_direct_address, is_tail_address, unmap_ipv4, validate_device_id};
use crate::hooks::BoxFuture;
use crate::wire::{HELLO_KIND, HELLO_VERSION, HelloReply, HelloRequest, read_json_frame, write_json_frame};

pub const LAN_MAGIC: &str = "mpt-discovery";
pub const LAN_VERSION: i32 = 1;
pub const LAN_WHO_IS: &str = "who-is";
pub const LAN_HERE: &str = "here";
pub const LAN_PORT: u16 = 47166;
pub const LAN_GROUP_ADDRESS: Ipv4Addr = Ipv4Addr::new(239, 255, 77, 80);
pub const LAN_MAX_DATAGRAM_BYTES: usize = 512;
pub const LAN_NONCE_LENGTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredDevice {
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub port: u16,
    pub platform: String,
}

#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    pub window: Duration,
    pub probe_timeout: Duration,
    pub connect_timeout: Duration,
    pub max_concurrency: usize,
    pub max_candidates: usize,
    pub port: u16,
    pub lan_port: u16,
    pub lan_enabled: bool,
    pub tailscale_enabled: bool,
    pub lan_reply_window: Duration,
    pub lan_solicitation_attempts: usize,
    pub local_device: Option<DiscoveredDevice>,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(5),
            probe_timeout: Duration::from_secs(3),
            connect_timeout: Duration::from_secs(2),
            max_concurrency: 8,
            max_candidates: 64,
            port: FILE_PORT,
            lan_port: LAN_PORT,
            lan_enabled: true,
            tailscale_enabled: true,
            lan_reply_window: Duration::from_millis(1500),
            lan_solicitation_attempts: 2,
            local_device: None,
        }
    }
}

impl DiscoveryOptions {
    pub fn self_device_id(&self) -> &str {
        self.local_device
            .as_ref()
            .map(|d| d.device_id.as_str())
            .unwrap_or("")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoverySource {
    Known,
    Lan,
    Tailscale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryOutcome {
    Completed,
    WindowExpired,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryDeviceResult {
    pub device: DiscoveredDevice,
    pub paired: bool,
    pub available: bool,
    pub source: DiscoverySource,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct DiscoveryReport {
    pub devices: Vec<DiscoveryDeviceResult>,
    pub outcome: DiscoveryOutcome,
    pub diagnostics: Vec<String>,
}

impl DiscoveryReport {
    pub fn state(&self) -> &'static str {
        match self.outcome {
            DiscoveryOutcome::Completed => "completed",
            DiscoveryOutcome::WindowExpired => "partial",
            DiscoveryOutcome::Unsupported => "unsupported",
        }
    }

    pub fn message(&self) -> &str {
        self.diagnostics.first().map(String::as_str).unwrap_or("")
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveryCandidate {
    pub device: DiscoveredDevice,
    pub paired: bool,
    pub source: DiscoverySource,
    pub rank: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityProbeStatus {
    Available,
    Unreachable,
    Rejected,
    LegacyProtocol,
    IdentityMismatch,
    Invalid,
}

#[derive(Debug, Clone)]
pub struct IdentityProbeResult {
    pub status: IdentityProbeStatus,
    pub device: DiscoveredDevice,
    pub message: String,
}

impl IdentityProbeResult {
    pub fn available(&self) -> bool {
        self.status == IdentityProbeStatus::Available
    }
}

pub trait CandidateSource: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn collect<'a>(
        &'a self,
        known: &'a [DiscoveredDevice],
        options: &'a DiscoveryOptions,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, (Vec<DiscoveryCandidate>, Vec<String>, bool)>;
}

pub trait IdentityProbe: Send + Sync + 'static {
    fn probe<'a>(
        &'a self,
        candidate: &'a DiscoveryCandidate,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, IdentityProbeResult>;
}

pub fn is_usable_candidate(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return false;
    }
    trimmed
        .parse::<IpAddr>()
        .is_ok_and(|ip| is_private_direct_address(unmap_ipv4(ip)))
}

pub fn normalize_addr(value: &str) -> String {
    let trimmed = value.trim();
    match trimmed.parse::<IpAddr>() {
        Ok(ip) => unmap_ipv4(ip).to_string(),
        Err(_) => trimmed.to_string(),
    }
}

pub fn is_valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 100 && !name.chars().any(char::is_control)
}

pub fn is_valid_platform(platform: &str) -> bool {
    !platform.trim().is_empty()
        && platform.len() <= 32
        && platform
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn is_valid_nonce(nonce: &str) -> bool {
    nonce.len() == LAN_NONCE_LENGTH && is_hex_str(nonce)
}

pub fn validate_hello_reply(reply: &HelloReply) -> String {
    if !reply.ok {
        return reply
            .message
            .clone()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "对方拒绝了身份查询。".to_string());
    }
    if reply
        .device_id
        .as_deref()
        .is_none_or(|id| validate_device_id(id).is_err())
    {
        return "对方应答缺少有效的设备标识。".to_string();
    }
    if reply.name.as_deref().is_none_or(|n| !is_valid_name(n)) {
        return "对方应答缺少有效的设备名。".to_string();
    }
    if reply
        .address
        .as_deref()
        .is_none_or(|a| !is_usable_candidate(a))
    {
        return "对方上报的地址不是局域网或 Tailnet 私网地址。".to_string();
    }
    if reply.port == 0 {
        return "对方上报的端口无效。".to_string();
    }
    if reply
        .platform
        .as_deref()
        .is_none_or(|p| !is_valid_platform(p))
    {
        return "对方应答缺少平台信息。".to_string();
    }
    String::new()
}

pub struct HelloIdentityProbe {
    options: DiscoveryOptions,
}

impl HelloIdentityProbe {
    pub fn new(options: DiscoveryOptions) -> Self {
        Self { options }
    }
}

impl IdentityProbe for HelloIdentityProbe {
    fn probe<'a>(
        &'a self,
        candidate: &'a DiscoveryCandidate,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, IdentityProbeResult> {
        Box::pin(async move {
            let device = candidate.device.clone();
            let Ok(ip) = device.address.trim().parse::<IpAddr>() else {
                return IdentityProbeResult {
                    status: IdentityProbeStatus::Invalid,
                    device,
                    message: "地址不是局域网或 Tailnet 私网地址，已跳过身份查询。".to_string(),
                };
            };
            let ip = unmap_ipv4(ip);
            if !is_private_direct_address(ip) {
                return IdentityProbeResult {
                    status: IdentityProbeStatus::Invalid,
                    device,
                    message: "地址不是局域网或 Tailnet 私网地址，已跳过身份查询。".to_string(),
                };
            }
            if device.port == 0 {
                return IdentityProbeResult {
                    status: IdentityProbeStatus::Invalid,
                    device,
                    message: "端口无效，已跳过身份查询。".to_string(),
                };
            }
            if !self.options.self_device_id().is_empty()
                && device.device_id == self.options.self_device_id()
            {
                return IdentityProbeResult {
                    status: IdentityProbeStatus::Invalid,
                    device,
                    message: "这是本机自己的地址，已跳过身份查询。".to_string(),
                };
            }

            let addr = SocketAddr::new(ip, device.port);
            let mut stream = tokio::select! {
                _ = cancel.cancelled() => {
                    return IdentityProbeResult {
                        status: IdentityProbeStatus::Unreachable,
                        device,
                        message: "发现窗口已结束，未完成身份查询。".to_string(),
                    };
                }
                res = tokio::time::timeout(self.options.connect_timeout, TcpStream::connect(addr)) => {
                    match res {
                        Ok(Ok(s)) => s,
                        Ok(Err(_)) => {
                            return IdentityProbeResult {
                                status: IdentityProbeStatus::Unreachable,
                                device,
                                message: "无法连接对方地址；对方可能未开启接收，或不在同一网络。".to_string(),
                            };
                        }
                        Err(_) => {
                            return IdentityProbeResult {
                                status: IdentityProbeStatus::Unreachable,
                                device,
                                message: format!(
                                    "对方在 {:.1} 秒内没有完成身份应答。",
                                    self.options.probe_timeout.as_secs_f64()
                                ),
                            };
                        }
                    }
                }
            };

            let exchange = async {
                let req = HelloRequest {
                    version: HELLO_VERSION,
                    kind: HELLO_KIND.to_string(),
                };
                write_json_frame(&mut stream, &req).await?;
                let reply: HelloReply = read_json_frame(&mut stream).await?;
                Ok::<HelloReply, anyhow::Error>(reply)
            };

            let reply = tokio::select! {
                _ = cancel.cancelled() => {
                    return IdentityProbeResult {
                        status: IdentityProbeStatus::Unreachable,
                        device,
                        message: "发现窗口已结束，未完成身份查询。".to_string(),
                    };
                }
                res = tokio::time::timeout(self.options.probe_timeout, exchange) => {
                    match res {
                        Ok(Ok(r)) => r,
                        Ok(Err(err)) => {
                            return IdentityProbeResult {
                                status: IdentityProbeStatus::Unreachable,
                                device,
                                message: format!("对方没有返回可识别的 MPT 身份应答：{err}"),
                            };
                        }
                        Err(_) => {
                            return IdentityProbeResult {
                                status: IdentityProbeStatus::Unreachable,
                                device,
                                message: format!(
                                    "对方在 {:.1} 秒内没有完成身份应答。",
                                    self.options.probe_timeout.as_secs_f64()
                                ),
                            };
                        }
                    }
                }
            };

            if !reply.ok {
                return IdentityProbeResult {
                    status: IdentityProbeStatus::Rejected,
                    device,
                    message: reply
                        .message
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| "对方拒绝了身份查询；可能是旧版接收器，或接收密钥已变更。".to_string()),
                };
            }
            let invalid = validate_hello_reply(&reply);
            if !invalid.is_empty() {
                return IdentityProbeResult {
                    status: IdentityProbeStatus::LegacyProtocol,
                    device,
                    message: format!("对方应答不是完整的 v3 身份帧：{invalid}"),
                };
            }
            let replied_id = reply.device_id.unwrap_or_default();
            let replied_name = reply.name.unwrap_or_default();
            let replied_platform = reply.platform.unwrap_or_default();
            if candidate.paired && !device.device_id.is_empty() && replied_id != device.device_id {
                return IdentityProbeResult {
                    status: IdentityProbeStatus::IdentityMismatch,
                    device,
                    message: format!(
                        "该地址应答的设备是 {replied_name}（{replied_id}），不是已配对的 {}；请重新导入对方连接码。",
                        candidate.device.name
                    ),
                };
            }
            IdentityProbeResult {
                status: IdentityProbeStatus::Available,
                device: DiscoveredDevice {
                    device_id: replied_id,
                    name: replied_name.clone(),
                    address: device.address,
                    port: device.port,
                    platform: replied_platform,
                },
                message: format!("对方接收服务已应答（{replied_name}）。"),
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanPacket {
    pub mpt: String,
    pub v: i32,
    pub kind: String,
    pub protocol: i32,
    #[serde(rename = "deviceId")]
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub port: u16,
    pub platform: String,
    pub nonce: String,
}

impl LanPacket {
    pub fn who_is(local: &DiscoveredDevice, nonce: &str) -> Self {
        Self::new(local, LAN_WHO_IS, nonce)
    }

    pub fn here(local: &DiscoveredDevice, nonce: &str) -> Self {
        Self::new(local, LAN_HERE, nonce)
    }

    fn new(local: &DiscoveredDevice, kind: &str, nonce: &str) -> Self {
        Self {
            mpt: LAN_MAGIC.to_string(),
            v: LAN_VERSION,
            kind: kind.to_string(),
            protocol: HELLO_VERSION,
            device_id: local.device_id.clone(),
            name: local.name.clone(),
            address: local.address.clone(),
            port: local.port,
            platform: local.platform.clone(),
            nonce: nonce.to_string(),
        }
    }

    pub fn encode(&self) -> anyhow::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > LAN_MAX_DATAGRAM_BYTES {
            bail!("发现报文超过 {LAN_MAX_DATAGRAM_BYTES} 字节。");
        }
        Ok(bytes)
    }

    pub fn try_decode(datagram: &[u8], source: IpAddr) -> Result<Self, &'static str> {
        if !is_private_direct_address(unmap_ipv4(source)) {
            return Err("来源不是局域网地址。");
        }
        if datagram.is_empty() || datagram.len() > LAN_MAX_DATAGRAM_BYTES {
            return Err("报文长度不在允许范围内。");
        }
        let packet: Self = serde_json::from_slice(datagram).map_err(|_| "报文不是有效的 JSON。")?;
        if packet.mpt != LAN_MAGIC {
            return Err("缺少 MPT 发现标识。");
        }
        if packet.v != LAN_VERSION {
            return Err("不支持的发现协议版本。");
        }
        if packet.kind != LAN_WHO_IS && packet.kind != LAN_HERE {
            return Err("未知的报文类型。");
        }
        if !(1..=1000).contains(&packet.protocol) {
            return Err("文件协议版本无效。");
        }
        if !is_valid_nonce(&packet.nonce) {
            return Err("随机数无效。");
        }
        if validate_device_id(&packet.device_id).is_err() {
            return Err("设备标识无效。");
        }
        if !is_valid_name(&packet.name) {
            return Err("设备名无效。");
        }
        if !is_usable_candidate(&packet.address) {
            return Err("上报的地址不是局域网或 Tailnet 私网地址。");
        }
        if packet.port == 0 {
            return Err("上报的端口无效。");
        }
        if !is_valid_platform(&packet.platform) {
            return Err("平台信息无效。");
        }
        Ok(packet)
    }
}

pub fn new_lan_nonce() -> anyhow::Result<String> {
    random_hex::<8>()
}

/// Per-source rate limiter matching legacy `LanReplyLimiter`.
pub struct LanReplyLimiter {
    interval_ms: i64,
    capacity: usize,
    last_reply: StdMutex<HashMap<String, i64>>,
}

impl LanReplyLimiter {
    pub fn new(interval: Duration, capacity: usize) -> Self {
        Self {
            interval_ms: interval.as_millis() as i64,
            capacity: capacity.max(1),
            last_reply: StdMutex::new(HashMap::new()),
        }
    }

    pub fn try_accept(&self, source: IpAddr, timestamp_ms: i64) -> bool {
        let key = source.to_string();
        let mut guard = self.last_reply.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&last) = guard.get(&key) {
            if timestamp_ms - last < self.interval_ms {
                return false;
            }
        }
        if guard.len() >= self.capacity {
            let cutoff = timestamp_ms - self.interval_ms;
            guard.retain(|_, v| *v > cutoff);
            if guard.len() >= self.capacity {
                let mut entries: Vec<(String, i64)> =
                    guard.iter().map(|(k, &v)| (k.clone(), v)).collect();
                entries.sort_by_key(|(_, ts)| *ts);
                for (k, _) in entries.into_iter().take(self.capacity / 2 + 1) {
                    guard.remove(&k);
                }
            }
        }
        guard.insert(key, timestamp_ms);
        true
    }
}

/// Passive UDP multicast beacon matching legacy `DiscoveryBeacon`.
pub struct DiscoveryBeacon {
    cancel: CancellationToken,
    fault: Arc<StdMutex<String>>,
}

impl DiscoveryBeacon {
    pub async fn start(local: DiscoveredDevice, lan_port: u16) -> Result<Self, String> {
        if validate_device_id(&local.device_id).is_err() {
            return Err("设备标识无效，无法开启可被发现。".to_string());
        }
        if !is_valid_name(&local.name) {
            return Err("设备名无效，无法开启可被发现。".to_string());
        }
        if !is_usable_candidate(&local.address) {
            return Err("本机没有可用的局域网或 Tailnet 私网地址，无法开启可被发现。".to_string());
        }
        if local.port == 0 {
            return Err("接收端口无效，无法开启可被发现。".to_string());
        }

        let std_sock = std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, lan_port))
            .map_err(|e| format!("无法绑定局域网发现端口（UDP {lan_port}）：{e}"))?;
        std_sock
            .set_multicast_ttl_v4(1)
            .map_err(|e| format!("无法设置多播 TTL：{e}"))?;
        let _ = std_sock.set_multicast_loop_v4(true);

        let iface = local
            .address
            .parse::<Ipv4Addr>()
            .ok()
            .filter(|ip| !is_tail_address(IpAddr::V4(*ip)))
            .unwrap_or(Ipv4Addr::UNSPECIFIED);
        if std_sock
            .join_multicast_v4(&LAN_GROUP_ADDRESS, &iface)
            .is_err()
            && std_sock
                .join_multicast_v4(&LAN_GROUP_ADDRESS, &Ipv4Addr::UNSPECIFIED)
                .is_err()
        {
            return Err(format!("无法在任何网络接口上加入局域网发现组（UDP {lan_port}）。"));
        }
        std_sock
            .set_nonblocking(true)
            .map_err(|e| format!("无法切换到非阻塞 UDP：{e}"))?;
        let sock = UdpSocket::from_std(std_sock)
            .map_err(|e| format!("无法初始化局域网发现通道：{e}"))?;

        if let Ok(nonce) = new_lan_nonce() {
            if let Ok(bytes) = LanPacket::who_is(&local, &nonce).encode() {
                let target = SocketAddrV4::new(LAN_GROUP_ADDRESS, lan_port);
                let _ = sock.send_to(&bytes, target).await;
            }
        }

        let cancel = CancellationToken::new();
        let fault = Arc::new(StdMutex::new(String::new()));
        let task_cancel = cancel.clone();
        let task_fault = Arc::clone(&fault);
        let limiter = LanReplyLimiter::new(Duration::from_secs(1), 64);
        let started = Instant::now();

        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut consecutive_errors = 0u32;
            loop {
                let recv = tokio::select! {
                    _ = task_cancel.cancelled() => return,
                    res = sock.recv_from(&mut buf) => res,
                };
                let (len, src) = match recv {
                    Ok(pair) => {
                        consecutive_errors = 0;
                        pair
                    }
                    Err(err) => {
                        consecutive_errors += 1;
                        if consecutive_errors >= 20 {
                            let mut guard = task_fault.lock().unwrap_or_else(|e| e.into_inner());
                            *guard = format!("局域网发现接收失败：{err}");
                            return;
                        }
                        continue;
                    }
                };
                let Ok(packet) = LanPacket::try_decode(&buf[..len], src.ip()) else {
                    continue;
                };
                if packet.device_id == local.device_id || packet.kind != LAN_WHO_IS {
                    continue;
                }
                let tick_ms = started.elapsed().as_millis() as i64;
                if !limiter.try_accept(src.ip(), tick_ms) {
                    continue;
                }
                if let Ok(bytes) = LanPacket::here(&local, &packet.nonce).encode() {
                    let _ = sock.send_to(&bytes, src).await;
                }
            }
        });

        Ok(Self { cancel, fault })
    }

    pub fn is_running(&self) -> bool {
        !self.cancel.is_cancelled() && self.fault().is_empty()
    }

    pub fn fault(&self) -> String {
        self.fault
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscalePeer {
    pub stable_id: String,
    pub host_name: String,
    pub dns_name: String,
    pub os: String,
    pub addresses: Vec<String>,
    pub online: bool,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleStatus {
    pub backend_state: String,
    pub peers: Vec<TailscalePeer>,
}

impl TailscaleStatus {
    pub fn running(&self) -> bool {
        self.backend_state.eq_ignore_ascii_case("Running")
    }
}

#[derive(Deserialize)]
struct TsDocument {
    #[serde(rename = "BackendState", alias = "backendState")]
    backend_state: Option<String>,
    #[serde(rename = "Peer", alias = "peer")]
    peer: Option<HashMap<String, Option<TsPeerDto>>>,
}

#[derive(Deserialize)]
struct TsPeerDto {
    #[serde(rename = "ID", alias = "id")]
    id: Option<String>,
    #[serde(rename = "HostName", alias = "hostName")]
    host_name: Option<String>,
    #[serde(rename = "DNSName", alias = "dnsName")]
    dns_name: Option<String>,
    #[serde(rename = "OS", alias = "os")]
    os: Option<String>,
    #[serde(rename = "TailscaleIPs", alias = "tailscaleIPs")]
    tailscale_ips: Option<Vec<String>>,
    #[serde(rename = "Online", alias = "online", default)]
    online: bool,
    #[serde(rename = "Active", alias = "active", default)]
    active: bool,
    #[serde(rename = "ShareeNode", alias = "shareeNode", default)]
    sharee_node: bool,
}

/// Parses `tailscale status --json` output, skipping `ShareeNode: true` entries.
pub fn parse_tailscale_status(json: &str) -> anyhow::Result<TailscaleStatus> {
    let doc: TsDocument = serde_json::from_str(json)?;
    let mut peers = Vec::new();
    for (key, maybe_peer) in doc.peer.unwrap_or_default() {
        let Some(peer) = maybe_peer else {
            continue;
        };
        if peer.sharee_node {
            continue;
        }
        let addresses: Vec<String> = peer
            .tailscale_ips
            .unwrap_or_default()
            .into_iter()
            .filter(|a| is_usable_candidate(a))
            .collect();
        if addresses.is_empty() {
            continue;
        }
        let host_name = match peer.host_name.as_deref() {
            Some(h) if !h.trim().is_empty() => h.trim().to_string(),
            _ => {
                let dns = peer.dns_name.as_deref().unwrap_or("");
                let label = dns.trim_end_matches('.').split('.').next().unwrap_or("");
                if !label.is_empty() {
                    label.to_string()
                } else {
                    "Tailscale 设备".to_string()
                }
            }
        };
        peers.push(TailscalePeer {
            stable_id: peer.id.unwrap_or(key),
            host_name,
            dns_name: peer.dns_name.unwrap_or_default(),
            os: peer.os.unwrap_or_default(),
            addresses,
            online: peer.online,
            active: peer.active,
        });
    }
    Ok(TailscaleStatus {
        backend_state: doc.backend_state.unwrap_or_default(),
        peers,
    })
}

pub struct TailscalePeerSource;

impl CandidateSource for TailscalePeerSource {
    fn name(&self) -> &str {
        "Tailscale"
    }

    fn collect<'a>(
        &'a self,
        _known: &'a [DiscoveredDevice],
        options: &'a DiscoveryOptions,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, (Vec<DiscoveryCandidate>, Vec<String>, bool)> {
        Box::pin(async move {
            let cli_candidates: &[&str] = if cfg!(windows) {
                &[r"C:\Program Files\Tailscale\tailscale.exe", "tailscale.exe"]
            } else if cfg!(target_os = "macos") {
                &[
                    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
                    "/usr/local/bin/tailscale",
                    "/opt/homebrew/bin/tailscale",
                    "tailscale",
                ]
            } else if cfg!(target_os = "linux") {
                &["/usr/bin/tailscale", "/usr/local/bin/tailscale", "tailscale"]
            } else {
                &[]
            };

            if cli_candidates.is_empty() {
                return (
                    Vec::new(),
                    vec!["当前平台没有可用的 Tailscale CLI。".to_string()],
                    false,
                );
            }

            let mut diagnostics = Vec::new();
            for cli in cli_candidates {
                let mut cmd = tokio::process::Command::new(cli);
                cmd.args(["status", "--json"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);
                #[cfg(windows)]
                {
                    cmd.creation_flags(0x0800_0000);
                }

                let output = tokio::select! {
                    _ = cancel.cancelled() => return (Vec::new(), vec!["Tailscale：没有在本次发现窗口内完成。".to_string()], true),
                    res = tokio::time::timeout(Duration::from_secs(3), cmd.output()) => match res {
                        Ok(Ok(out)) => out,
                        Ok(Err(_)) => continue,
                        Err(_) => {
                            diagnostics.push(format!("Tailscale CLI（{cli}）读取超时。"));
                            continue;
                        }
                    }
                };
                if !output.status.success() || output.stdout.is_empty() {
                    continue;
                }
                let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
                    diagnostics.push(format!("Tailscale CLI（{cli}）输出编码无效。"));
                    continue;
                };
                match parse_tailscale_status(stdout) {
                    Ok(status) => {
                        let mut candidates = Vec::new();
                        let self_addr = options
                            .local_device
                            .as_ref()
                            .map(|d| normalize_addr(&d.address));
                        let running=status.running();
                        for peer in status.peers {
                            let preferred = peer
                                .addresses
                                .iter()
                                .find(|a| a.contains('.'))
                                .or_else(|| peer.addresses.first());
                            let Some(address) = preferred else {
                                continue;
                            };
                            if self_addr.as_deref() == Some(normalize_addr(address).as_str()) {
                                continue;
                            }
                            let name = if is_valid_name(&peer.host_name) {
                                peer.host_name
                            } else {
                                "Tailscale 设备".to_string()
                            };
                            let platform = peer.os.trim().to_ascii_lowercase();
                            let platform = if is_valid_platform(&platform) {
                                platform
                            } else {
                                String::new()
                            };
                            candidates.push(DiscoveryCandidate {
                                device: DiscoveredDevice {
                                    device_id: String::new(),
                                    name,
                                    address: address.clone(),
                                    port: options.port,
                                    platform,
                                },
                                paired: false,
                                source: DiscoverySource::Tailscale,
                                rank: if peer.online || peer.active { 2 } else { 3 },
                            });
                        }
                        if !running {
                            diagnostics.push(format!(
                                "Tailscale 后端状态是 {}，节点可能都无法应答。",
                                status.backend_state
                            ));
                        }
                        diagnostics.push(if candidates.is_empty() {
                            "Tailscale 上没有其他节点。".to_string()
                        } else {
                            format!("Tailscale 返回 {} 个候选节点。", candidates.len())
                        });
                        return (candidates, diagnostics, true);
                    }
                    Err(err) => {
                        diagnostics.push(format!("Tailscale CLI（{cli}）的输出无法解析：{err}"));
                    }
                }
            }

            diagnostics.insert(0, "Tailscale 不可用，本次没有 Tailnet 候选。".to_string());
            (Vec::new(), diagnostics, false)
        })
    }
}

pub struct DeviceDiscovery {
    options: DiscoveryOptions,
    sources: Vec<Arc<dyn CandidateSource>>,
    probe: Arc<dyn IdentityProbe>,
}

impl DeviceDiscovery {
    pub fn new(
        options: DiscoveryOptions,
        sources: Option<Vec<Arc<dyn CandidateSource>>>,
        probe: Option<Arc<dyn IdentityProbe>>,
    ) -> Self {
        let probe = probe.unwrap_or_else(|| Arc::new(HelloIdentityProbe::new(options.clone())));
        let sources = sources.unwrap_or_else(|| {
            let mut list: Vec<Arc<dyn CandidateSource>> = Vec::new();
            if options.tailscale_enabled {
                list.push(Arc::new(TailscalePeerSource));
            }
            list
        });
        Self {
            options,
            sources,
            probe,
        }
    }

    pub async fn discover(
        &self,
        known: &[DiscoveredDevice],
        cancel: CancellationToken,
    ) -> anyhow::Result<DiscoveryReport> {
        let deadline = Instant::now() + self.options.window;
        let window_cancel = cancel.child_token();
        let mut diagnostics = Vec::new();
        let mut candidates = Vec::new();

        for device in known {
            if !self.options.self_device_id().is_empty()
                && device.device_id == self.options.self_device_id()
            {
                continue;
            }
            candidates.push(DiscoveryCandidate {
                device: device.clone(),
                paired: true,
                source: DiscoverySource::Known,
                rank: 0,
            });
        }

        let collect_budget = self
            .options
            .window
            .saturating_sub(self.options.probe_timeout)
            .max(Duration::from_millis(250))
            .min(self.options.window);

        let mut supported_sources = 0usize;
        let mut collect_handles = Vec::new();
        for source in &self.sources {
            let src = Arc::clone(source);
            let known_owned = known.to_vec();
            let opts = self.options.clone();
            let child = window_cancel.child_token();
            collect_handles.push(tokio::spawn(async move {
                let res = tokio::time::timeout(
                    collect_budget,
                    src.collect(&known_owned, &opts, child),
                )
                .await;
                match res {
                    Ok(v) => v,
                    Err(_) => (
                        Vec::new(),
                        vec![format!("{}：没有在本次发现窗口内完成。", src.name())],
                        true,
                    ),
                }
            }));
        }
        for handle in collect_handles {
            if cancel.is_cancelled() {
                bail!("操作已取消。");
            }
            if let Ok((found, diags, supported)) = handle.await {
                if supported {
                    supported_sources += 1;
                }
                diagnostics.extend(diags);
                candidates.extend(found);
            }
        }
        if self.sources.is_empty() {
            diagnostics.push("没有启用的发现来源。".to_string());
        }

        let ordered = dedupe_candidates(candidates, self.options.self_device_id(), &mut diagnostics);
        let mut probeable = Vec::new();
        let mut blocked = Vec::new();
        for c in ordered {
            if is_usable_candidate(&c.device.address) && c.device.port > 0 {
                probeable.push(c);
            } else {
                blocked.push(c);
            }
        }
        if !blocked.is_empty() {
            diagnostics.push(format!(
                "{} 个候选的地址或端口不是局域网或 Tailnet 私网地址，已跳过身份查询。",
                blocked.len()
            ));
        }

        let max_candidates = self.options.max_candidates.max(1);
        let capped: Vec<DiscoveryCandidate> = if probeable.len() > max_candidates {
            diagnostics.push(format!(
                "候选超过本次上限 {max_candidates} 个，其余 {} 个未做身份查询。",
                probeable.len() - max_candidates
            ));
            probeable.split_off(max_candidates)
        } else {
            Vec::new()
        };

        let gate = Arc::new(Semaphore::new(self.options.max_concurrency.max(1)));
        let mut probe_handles = Vec::new();
        let mut expired = false;
        for candidate in probeable {
            let probe = Arc::clone(&self.probe);
            let gate = Arc::clone(&gate);
            let child = cancel.child_token();
            probe_handles.push(tokio::spawn(async move {
                let Ok(_permit) = gate.acquire_owned().await else {
                    return (
                        candidate.clone(),
                        IdentityProbeResult {
                            status: IdentityProbeStatus::Unreachable,
                            device: candidate.device,
                            message: "发现窗口已结束，未完成身份查询。".to_string(),
                        },
                        true,
                    );
                };
                let now = Instant::now();
                if now >= deadline {
                    return (
                        candidate.clone(),
                        IdentityProbeResult {
                            status: IdentityProbeStatus::Unreachable,
                            device: candidate.device,
                            message: "发现窗口已结束，未完成身份查询。".to_string(),
                        },
                        true,
                    );
                }
                let remaining = deadline - now;
                match tokio::time::timeout(remaining, probe.probe(&candidate, child)).await {
                    Ok(res) => {
                        let timed_out = res.status == IdentityProbeStatus::Unreachable
                            && Instant::now() >= deadline;
                        (candidate, res, timed_out)
                    }
                    Err(_) => (
                        candidate.clone(),
                        IdentityProbeResult {
                            status: IdentityProbeStatus::Unreachable,
                            device: candidate.device,
                            message: "发现窗口已结束，未完成身份查询。".to_string(),
                        },
                        true,
                    ),
                }
            }));
        }

        let mut outcomes = Vec::new();
        for handle in probe_handles {
            if cancel.is_cancelled() {
                bail!("操作已取消。");
            }
            if let Ok((cand, res, did_expire)) = handle.await {
                expired |= did_expire;
                outcomes.push((cand, res));
            }
        }

        let known_ids: HashSet<String> = known.iter().map(|d| d.device_id.clone()).collect();
        let devices = assemble_results(outcomes, blocked, capped, &known_ids, max_candidates, &mut diagnostics);

        let outcome = if supported_sources == 0 && known.is_empty() {
            DiscoveryOutcome::Unsupported
        } else if expired || Instant::now() >= deadline {
            DiscoveryOutcome::WindowExpired
        } else {
            DiscoveryOutcome::Completed
        };

        Ok(DiscoveryReport {
            devices,
            outcome,
            diagnostics,
        })
    }
}

fn dedupe_candidates(
    candidates: Vec<DiscoveryCandidate>,
    self_device_id: &str,
    diagnostics: &mut Vec<String>,
) -> Vec<DiscoveryCandidate> {
    let paired_ids: HashSet<String> = candidates
        .iter()
        .filter(|c| c.paired && !c.device.device_id.is_empty())
        .map(|c| c.device.device_id.clone())
        .collect();
    let total_input = candidates.len();
    let mut by_addr: HashMap<String, DiscoveryCandidate> = HashMap::new();

    for c in candidates {
        if !self_device_id.is_empty() && c.device.device_id == self_device_id {
            continue;
        }
        let addr = normalize_addr(&c.device.address);
        if addr.is_empty() {
            diagnostics.push(format!("已忽略没有地址的候选（{}）。", c.device.name));
            continue;
        }
        let key = format!("{}:{}" , addr.to_ascii_lowercase(), c.device.port);
        if let Some(existing) = by_addr.remove(&key) {
            let (mut primary, other) = if existing.rank <= c.rank {
                (existing, c)
            } else {
                (c, existing)
            };
            if primary.device.device_id.is_empty() {
                primary.device.device_id = other.device.device_id;
            }
            if primary.device.name.is_empty() {
                primary.device.name = other.device.name;
            }
            if primary.device.platform.is_empty() {
                primary.device.platform = other.device.platform;
            }
            primary.paired = primary.paired || other.paired;
            by_addr.insert(key, primary);
        } else {
            by_addr.insert(key, c);
        }
    }

    let mut merged: Vec<DiscoveryCandidate> = by_addr
        .into_values()
        .map(|mut c| {
            if !c.paired && !c.device.device_id.is_empty() && paired_ids.contains(&c.device.device_id)
            {
                c.paired = true;
            }
            c
        })
        .collect();

    if total_input > merged.len() {
        diagnostics.push(format!("已合并 {} 个重复候选。", total_input - merged.len()));
    }

    merged.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| a.device.name.to_ascii_lowercase().cmp(&b.device.name.to_ascii_lowercase()))
            .then_with(|| a.device.address.cmp(&b.device.address))
    });
    merged
}

fn assemble_results(
    outcomes: Vec<(DiscoveryCandidate, IdentityProbeResult)>,
    blocked: Vec<DiscoveryCandidate>,
    capped: Vec<DiscoveryCandidate>,
    known_ids: &HashSet<String>,
    max_candidates: usize,
    diagnostics: &mut Vec<String>,
) -> Vec<DiscoveryDeviceResult> {
    let mut output: Vec<DiscoveryDeviceResult> = Vec::new();
    let mut by_device_id: HashMap<String, usize> = HashMap::new();
    let mut dropped = 0usize;

    for (cand, res) in outcomes {
        if !res.available() {
            if cand.paired {
                output.push(DiscoveryDeviceResult {
                    device: cand.device,
                    paired: true,
                    available: false,
                    source: cand.source,
                    message: res.message,
                });
            } else {
                dropped += 1;
            }
            continue;
        }
        let paired = cand.paired || known_ids.contains(&res.device.device_id);
        let entry = DiscoveryDeviceResult {
            device: res.device,
            paired,
            available: true,
            source: cand.source,
            message: res.message,
        };
        if let Some(&idx) = by_device_id.get(&entry.device.device_id) {
            if !output[idx].paired && entry.paired {
                output[idx] = entry;
            }
            continue;
        }
        by_device_id.insert(entry.device.device_id.clone(), output.len());
        output.push(entry);
    }

    for cand in blocked {
        if cand.paired {
            output.push(DiscoveryDeviceResult {
                device: cand.device,
                paired: true,
                available: false,
                source: cand.source,
                message: "地址或端口不是有效的局域网或 Tailnet 私网地址，已跳过身份查询。".to_string(),
            });
        } else {
            dropped += 1;
        }
    }
    for cand in capped {
        if cand.paired {
            output.push(DiscoveryDeviceResult {
                device: cand.device,
                paired: true,
                available: false,
                source: cand.source,
                message: format!("超过本次发现上限 {max_candidates} 个，未做身份查询。"),
            });
        } else {
            dropped += 1;
        }
    }

    if dropped > 0 {
        diagnostics.push(format!(
            "{dropped} 个候选没有通过 v3 身份查询或地址无效，未加入设备列表（旧版接收器或未运行接收服务）。"
        ));
    }

    output.sort_by(|a, b| {
        b.paired
            .cmp(&a.paired)
            .then_with(|| b.available.cmp(&a.available))
            .then_with(|| a.device.name.to_ascii_lowercase().cmp(&b.device.name.to_ascii_lowercase()))
            .then_with(|| a.device.address.cmp(&b.device.address))
    });
    output
}
