//! Public relay client, reverse cloud stream relay client, and shared Tail/Public locator transfer.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, Method, Response, StatusCode};
use serde_json::Value;
use tokio::io::AsyncRead;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::http_util::{
    align_request_expiry, basic_auth_header, build_no_redirect_client, download_to_writer,
    read_bytes_bounded, send_bounded, send_streaming_request,
};
use crate::models::{
    AssistantItemKind, AssistantManifest, AssistantReceipt, CloudAttachmentOffer,
    CloudPayloadRequest, CloudShareLocator, SharedLocator, SharedPublicCopyCompletion,
    SharedPublicCopyRequest, SharedPublishResult,
};
use crate::redact::{encode_path_segment, new_id_hex_32, percent_decode_strict};
use crate::validation::{
    MAX_RECEIPTS_PER_ITEM, commit_file, is_any_hex_32, is_url_loopback, partial_path,
    validate_device_id, validate_hex_key_64, validate_item_id,
};
use crate::webdav::{OpenListClient, RelayUnavailableError};
use crate::xml::parse_multistatus;

pub const PRODUCTION_BASE_URL: &str = "https://proxy.lixinrui000.cn";
pub const TAIL_RELAY_BASE_URL: &str = "http://mpt-relay.tail.lixinrui000.cn";
pub const DAV_PATH: &str = "/mpt/relay/dav/";
pub const CONVERSATIONS_PATH: &str = "/mpt/relay/v1/conversations";
pub const CHANGES_PATH: &str = "/mpt/relay/v1/changes";
pub const PUBLIC_ROOM_AUTH_PATH: &str = "/mpt/relay/v1/public-room/authorizations";
pub const HEALTH_PATH: &str = "/mpt/relay/health";
pub const CLOUD_REQUESTS_PATH: &str = "/mpt/relay/v1/cloud/requests";
pub const LOCATOR_ROOT: &str = "assistant-locator";

pub const LONG_POLL_BUDGET: Duration = Duration::from_secs(35);
const REGISTRATION_BUDGET: Duration = Duration::from_secs(20);
const LOCATOR_MAX_BYTES: usize = 16 * 1024;
const REQUEST_MAX_BYTES: usize = 2 * 1024;
const LISTING_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Distinct non-retryable auth failure (401/403) from the public relay.
#[derive(Debug, Clone)]
pub struct PublicRelayAuthError {
    pub message: String,
}

impl fmt::Display for PublicRelayAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for PublicRelayAuthError {}

/// Default public relay transport for the assistant shared conversation.
pub struct PublicRelayClient {
    http: Client,
    base: Url,
    conversation_id: String,
    conversation_key: String,
    authorization: HeaderValue,
}

impl PublicRelayClient {
    pub fn new(conversation_id: &str, conversation_key: &str, base: Option<Url>) -> Result<Self> {
        let cid = validate_device_id(conversation_id)?;
        validate_hex_key_64(conversation_key, "会话密钥格式不正确。")?;
        let base_url = match base {
            Some(u) => u,
            None => Url::parse(PRODUCTION_BASE_URL)?,
        };
        let authorization = basic_auth_header(&cid, conversation_key)?;
        let http = build_no_redirect_client(Duration::from_secs(15), false)?;
        Ok(Self {
            http,
            base: base_url,
            conversation_id: cid,
            conversation_key: conversation_key.to_string(),
            authorization,
        })
    }

    pub fn base_url(&self) -> &Url {
        &self.base
    }

    pub fn dav_root(&self) -> Result<Url> {
        Ok(self.base.join(DAV_PATH)?)
    }

    pub fn create_dav_client(&self) -> Result<OpenListClient> {
        OpenListClient::new(
            self.dav_root()?.as_str(),
            &self.conversation_id,
            &self.conversation_key,
        )
    }

    pub async fn register(&self, cancel: &CancellationToken) -> Result<()> {
        let url = self.base.join(CONVERSATIONS_PATH)?;
        let builder = self
            .http
            .post(url)
            .header(AUTHORIZATION, self.authorization.clone());
        let resp = send_bounded(
            builder,
            REGISTRATION_BUDGET,
            cancel,
            "注册文件助手会话超时，请检查公网连接。",
        )
        .await?;
        if matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(anyhow::Error::new(PublicRelayAuthError {
                message: "文件助手会话密钥与服务器不一致，请重新扫描连接码。".to_string(),
            }));
        }
        if !resp.status().is_success() {
            bail!("文件助手服务器返回 HTTP {}。", resp.status().as_u16());
        }
        Ok(())
    }

    pub async fn changes(&self, since: Option<i64>, cancel: &CancellationToken) -> Result<i64> {
        let path = match since {
            Some(rev) => format!("{CHANGES_PATH}?since={rev}"),
            None => CHANGES_PATH.to_string(),
        };
        let url = self.base.join(&path)?;
        let builder = self
            .http
            .get(url)
            .header(AUTHORIZATION, self.authorization.clone());
        let resp = send_bounded(
            builder,
            LONG_POLL_BUDGET,
            cancel,
            "等待文件助手事件超时。",
        )
        .await?;
        if matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(anyhow::Error::new(PublicRelayAuthError {
                message: "文件助手会话密钥与服务器不一致，请重新扫描连接码。".to_string(),
            }));
        }
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(since.unwrap_or(0));
        }
        if !resp.status().is_success() {
            bail!("文件助手服务器返回 HTTP {}。", resp.status().as_u16());
        }
        let bytes = read_bytes_bounded(
            resp,
            64 * 1024,
            LONG_POLL_BUDGET,
            cancel,
            "文件助手服务器响应过大。",
        )
        .await?;
        let doc: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("文件助手服务器没有返回 revision。"))?;
        doc.get("revision")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow::anyhow!("文件助手服务器没有返回 revision。"))
    }
}

/// Requests a revocable public-room grant (`POST /mpt/relay/v1/public-room/authorizations`).
pub async fn request_public_room_authorization(
    base: &Url,
    device_id: &str,
    cancel: &CancellationToken,
) -> Result<(String, String)> {
    validate_device_id(device_id)?;
    let http = build_no_redirect_client(Duration::from_secs(15), false)?;
    let url = base.join(PUBLIC_ROOM_AUTH_PATH)?;
    let resp = send_bounded(
        http.post(url).json(&serde_json::json!({ "deviceId": device_id })),
        Duration::from_secs(20),
        cancel,
        "暂时无法连接服务器，请检查网络后重试。",
    )
    .await?;
    if resp.status() == StatusCode::FORBIDDEN {
        return Err(anyhow::Error::new(RelayUnavailableError {
            status: StatusCode::FORBIDDEN,
            message: "服务器暂未开放公屏授权，请稍后重试。".to_string(),
        }));
    }
    if !resp.status().is_success() {
        bail!("无法取得公屏授权（HTTP {}），请重试。", resp.status().as_u16());
    }
    let bytes = read_bytes_bounded(
        resp,
        64 * 1024,
        Duration::from_secs(20),
        cancel,
        "公屏授权响应过大。",
    )
    .await?;
    let grant: Value = serde_json::from_slice(&bytes)?;
    let room = grant
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("公屏授权响应缺少 conversationId。"))?
        .to_string();
    let token = grant
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("公屏授权响应缺少 token。"))?
        .to_string();
    // Validate identity before caller persists anything.
    let _check = PublicRelayClient::new(&room, &token, Some(base.clone()))?;
    Ok((room, token))
}

/// Reverse cloud payload streaming & Quark share locator client (`CloudRelayClient.cs` parity).
pub struct CloudRelayClient {
    http: Client,
    endpoint: Url,
    conversation_id: String,
    authorization: HeaderValue,
}

impl CloudRelayClient {
    pub fn new(conversation_id: &str, conversation_key: &str, endpoint: Option<Url>) -> Result<Self> {
        let cid = validate_device_id(conversation_id)?;
        validate_hex_key_64(conversation_key, "会话凭据无效。")?;
        let base = match endpoint {
            Some(u) => u,
            None => Url::parse(PRODUCTION_BASE_URL)?,
        };
        let authorization = basic_auth_header(&cid, conversation_key)?;
        let http = build_no_redirect_client(Duration::from_secs(30), false)?;
        Ok(Self {
            http,
            endpoint: base,
            conversation_id: cid,
            authorization,
        })
    }

    pub async fn read_payload_route(
        &self,
        message: &AssistantManifest,
        cancel: &CancellationToken,
    ) -> Option<String> {
        let item_id = validate_item_id(&message.id).ok()?;
        let locator_url = self
            .endpoint
            .join(&format!(
                "/mpt/relay/dav/cloud-locator/{}/{item_id}/manifest.json",
                self.conversation_id
            ))
            .ok()?;
        let resp = send_bounded(
            self.http
                .get(locator_url)
                .header(AUTHORIZATION, self.authorization.clone()),
            Duration::from_secs(2),
            cancel,
            "timeout",
        )
        .await
        .ok()?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Some("public-relay".to_string());
        }
        if !resp.status().is_success() {
            return None;
        }
        let bytes = read_bytes_bounded(
            resp,
            LOCATOR_MAX_BYTES,
            Duration::from_secs(2),
            cancel,
            "too large",
        )
        .await
        .ok()?;
        let offer: CloudAttachmentOffer = serde_json::from_slice(&bytes).ok()?;
        if offer.conversation_id != self.conversation_id
            || offer.route != crate::models::CLOUD_STREAM_ROUTE
            || !message.same_message(&offer.message)
        {
            return None;
        }
        // PROPFIND checks physical storage rather than virtual GET/HEAD cloud stream.
        let propfind = Method::from_bytes(b"PROPFIND").ok()?;
        let physical_url = self
            .endpoint
            .join(&format!(
                "/mpt/relay/dav/assistant/{}/{item_id}/payload",
                self.conversation_id
            ))
            .ok()?;
        let stored = send_bounded(
            self.http
                .request(propfind, physical_url)
                .header(AUTHORIZATION, self.authorization.clone())
                .header("Depth", "0"),
            Duration::from_secs(2),
            cancel,
            "timeout",
        )
        .await
        .ok()?;
        if stored.status() == StatusCode::NOT_FOUND {
            Some("cloud".to_string())
        } else if stored.status().is_success() {
            Some("public-relay".to_string())
        } else {
            None
        }
    }

    pub async fn available(&self, cancel: &CancellationToken) -> Result<bool> {
        let url = self.endpoint.join(HEALTH_PATH)?;
        let resp = send_bounded(
            self.http
                .get(url)
                .header(AUTHORIZATION, self.authorization.clone()),
            Duration::from_secs(5),
            cancel,
            "timeout",
        )
        .await?;
        if !resp.status().is_success() {
            return Ok(false);
        }
        let bytes = read_bytes_bounded(resp, 64 * 1024, Duration::from_secs(5), cancel, "too large")
            .await?;
        let json: Value = serde_json::from_slice(&bytes)?;
        Ok(json
            .get("capabilities")
            .and_then(|c| c.get("cloudPayloadStream"))
            .and_then(Value::as_i64)
            == Some(1))
    }

    pub async fn publish(
        &self,
        offer: &CloudAttachmentOffer,
        share: Option<&CloudShareLocator>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if offer.conversation_id != self.conversation_id
            || offer.message.target_device_id.is_some()
            || offer.message.kind == AssistantItemKind::Text
        {
            bail!("网盘附件会话不符。");
        }
        self.send_simple(Method::POST, CONVERSATIONS_PATH, None, false, false, cancel)
            .await?;
        for root in ["cloud-locator", "assistant"] {
            for suffix in [
                format!("{root}/"),
                format!("{root}/{}/", self.conversation_id),
                format!("{root}/{}/{}/", self.conversation_id, offer.message.id),
            ] {
                let path = format!("{DAV_PATH}{suffix}");
                let mkcol = Method::from_bytes(b"MKCOL")?;
                self.send_simple(mkcol, &path, None, true, false, cancel)
                    .await?;
            }
        }
        if let Some(locator) = share {
            locator.validate(&self.conversation_id, &offer.message)?;
            let body = serde_json::to_vec(locator)?;
            let path = format!(
                "{DAV_PATH}assistant/{}/{}/cloud-share.json",
                self.conversation_id, offer.message.id
            );
            self.send_simple(Method::PUT, &path, Some(body), false, false, cancel)
                .await?;
        }
        let offer_body = serde_json::to_vec(offer)?;
        let offer_path = format!(
            "{DAV_PATH}cloud-locator/{}/{}/manifest.json",
            self.conversation_id, offer.message.id
        );
        self.send_simple(
            Method::PUT,
            &offer_path,
            Some(offer_body),
            false,
            share.is_some(),
            cancel,
        )
        .await?;
        let manifest_body = serde_json::to_vec(&offer.message)?;
        let manifest_path = format!(
            "{DAV_PATH}assistant/{}/{}/manifest.json",
            self.conversation_id, offer.message.id
        );
        self.send_simple(
            Method::PUT,
            &manifest_path,
            Some(manifest_body),
            false,
            false,
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn read_share(
        &self,
        message: &AssistantManifest,
        cancel: &CancellationToken,
    ) -> Result<Option<CloudShareLocator>> {
        let item_id = validate_item_id(&message.id)?;
        let url = self.endpoint.join(&format!(
            "{DAV_PATH}assistant/{}/{item_id}/cloud-share.json",
            self.conversation_id
        ))?;
        let resp = send_bounded(
            self.http
                .get(url)
                .header(AUTHORIZATION, self.authorization.clone()),
            Duration::from_secs(15),
            cancel,
            "暂时无法读取网盘分享，稍后自动重试。",
        )
        .await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!("暂时无法读取网盘分享，稍后自动重试。");
        }
        let bytes = read_bytes_bounded(
            resp,
            LOCATOR_MAX_BYTES,
            Duration::from_secs(15),
            cancel,
            "网盘分享信息过大。",
        )
        .await?;
        let share: CloudShareLocator = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("网盘分享信息不完整。"))?;
        share.validate(&self.conversation_id, message)?;
        Ok(Some(share))
    }

    pub async fn requests(
        &self,
        device_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<CloudPayloadRequest>> {
        let url = self.endpoint.join(&format!(
            "{CLOUD_REQUESTS_PATH}?deviceId={}&wait=25",
            crate::redact::percent_encode_strict(device_id)
        ))?;
        let resp = send_bounded(
            self.http
                .get(url)
                .header(AUTHORIZATION, self.authorization.clone()),
            Duration::from_secs(35),
            cancel,
            "网盘附件领取通道暂不可用。",
        )
        .await?;
        if !resp.status().is_success() {
            bail!("网盘附件领取通道暂不可用。");
        }
        let bytes = read_bytes_bounded(
            resp,
            1024 * 1024,
            Duration::from_secs(35),
            cancel,
            "网盘附件领取响应过大。",
        )
        .await?;
        let json: Value = serde_json::from_slice(&bytes)?;
        let reqs_val = json
            .get("requests")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("网盘附件领取通道响应缺少 requests。"))?;
        let mut requests: Vec<CloudPayloadRequest> = serde_json::from_value(reqs_val)?;
        if let Some(server_time_str) = json.get("serverTime").and_then(Value::as_str) {
            if let Some(server_time) = crate::redact::parse_iso_timestamp(server_time_str) {
                let local_now = Utc::now();
                for req in &mut requests {
                    req.expires_at = align_request_expiry(req.expires_at, server_time, local_now);
                }
            }
        }
        Ok(requests)
    }

    pub async fn fulfil<R: AsyncRead + Unpin + Send + 'static>(
        &self,
        request: &CloudPayloadRequest,
        reader: R,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if !(1..=128).contains(&request.request_id.len())
            || !request
                .request_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("附件领取请求无效。");
        }
        let url = self.endpoint.join(&format!(
            "{CLOUD_REQUESTS_PATH}/{}/body",
            request.request_id
        ))?;
        let builder = self
            .http
            .put(url)
            .header(AUTHORIZATION, self.authorization.clone())
            .header("X-MPT-Cloud-Capability", &request.capability);
        let resp = send_streaming_request(
            builder,
            reader,
            Some(request.size),
            Duration::from_secs(60),
            None,
            cancel,
        )
        .await?;
        if !resp.status().is_success() {
            bail!("接收方尚未完成附件领取，请稍后重试。");
        }
        Ok(())
    }

    async fn send_simple(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        allow_existing: bool,
        allow_cloud_size_limit: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let url = self.endpoint.join(path)?;
        let mut builder = self
            .http
            .request(method, url)
            .header(AUTHORIZATION, self.authorization.clone());
        if let Some(bytes) = body {
            builder = builder
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .body(bytes);
        }
        let resp = send_bounded(
            builder,
            Duration::from_secs(30),
            cancel,
            "网盘附件消息发布超时，待发记录已保留。",
        )
        .await?;
        let status = resp.status();
        if allow_cloud_size_limit && status == StatusCode::PAYLOAD_TOO_LARGE {
            let bytes =
                read_bytes_bounded(resp, 4096, Duration::from_secs(10), cancel, "error too large")
                    .await?;
            if let Ok(json) = serde_json::from_slice::<Value>(&bytes) {
                if json.get("error").and_then(Value::as_str) == Some("invalid_cloud_size") {
                    return Ok(());
                }
            }
            bail!("网盘附件消息发布失败（HTTP 413），待发记录已保留。");
        }
        if !status.is_success() && !(allow_existing && status == StatusCode::METHOD_NOT_ALLOWED) {
            bail!(
                "网盘附件消息发布失败（HTTP {}），待发记录已保留。",
                status.as_u16()
            );
        }
        Ok(())
    }
}

// ---- Shared Tail + Public locator transport ---------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedRelayRoute {
    Public,
    Tail,
}

#[derive(Debug, Clone)]
pub struct SharedReceiveResult {
    pub path: Option<PathBuf>,
    pub waiting_for_public_copy: bool,
    pub error: Option<String>,
}

pub struct SharedLocatorClient {
    http: Client,
    content: OpenListClient,
    endpoint: Url,
    authorization: HeaderValue,
    pub conversation_id: String,
    pub route: SharedRelayRoute,
}

impl SharedLocatorClient {
    pub fn new(
        conversation_id: &str,
        conversation_key: &str,
        route: SharedRelayRoute,
        endpoint: Option<Url>,
    ) -> Result<Self> {
        let cid = validate_device_id(conversation_id)?;
        validate_hex_key_64(conversation_key, "共享会话密钥格式无效。")?;
        let default_url = match route {
            SharedRelayRoute::Tail => Url::parse(TAIL_RELAY_BASE_URL)?,
            SharedRelayRoute::Public => Url::parse(PRODUCTION_BASE_URL)?,
        };
        let resolved = endpoint.unwrap_or_else(|| default_url.clone());
        if !is_url_loopback(&resolved)
            && resolved.origin() != default_url.origin()
        {
            bail!("共享附件只能使用固定的可信中转。");
        }
        let authorization = basic_auth_header(&cid, conversation_key)?;
        let http = build_no_redirect_client(Duration::from_secs(4), false)?;
        let dav_root = resolved.join(DAV_PATH)?;
        let content = OpenListClient::new(dav_root.as_str(), &cid, conversation_key)?;
        Ok(Self {
            http,
            content,
            endpoint: resolved,
            authorization,
            conversation_id: cid,
            route,
        })
    }

    fn public_only(&self) -> Result<()> {
        if self.route != SharedRelayRoute::Public {
            bail!("共享发现、请求和回执必须写入公网控制命名空间。");
        }
        Ok(())
    }

    fn dav_url(&self, segments: &[&str], trailing_slash: bool) -> Result<Url> {
        let mut path = format!(
            "{DAV_PATH}{}",
            segments
                .iter()
                .map(|s| encode_path_segment(s))
                .collect::<Vec<_>>()
                .join("/")
        );
        if trailing_slash {
            path.push('/');
        }
        Ok(self.endpoint.join(&path)?)
    }

    pub async fn register(&self, cancel: &CancellationToken) -> Result<()> {
        let url = self.endpoint.join(CONVERSATIONS_PATH)?;
        let resp = self
            .send(Method::POST, url, None, None, Duration::from_secs(4), cancel)
            .await?;
        Self::check_resp(resp.status())
    }

    /// Unauthenticated capability probe (`sharedPayloadLocator == 1`).
    pub async fn supports_payload_locator(&self, cancel: &CancellationToken) -> Result<bool> {
        self.public_only()?;
        let url = self.endpoint.join(HEALTH_PATH)?;
        let res = send_bounded(
            self.http.get(url),
            Duration::from_secs(4),
            cancel,
            "timeout",
        )
        .await;
        let Ok(resp) = res else {
            return Ok(false);
        };
        if !resp.status().is_success() {
            return Ok(false);
        }
        let Ok(bytes) = read_bytes_bounded(
            resp,
            LOCATOR_MAX_BYTES,
            Duration::from_secs(4),
            cancel,
            "too large",
        )
        .await
        else {
            return Ok(false);
        };
        let Ok(json) = serde_json::from_slice::<Value>(&bytes) else {
            return Ok(false);
        };
        Ok(json
            .get("capabilities")
            .and_then(|c| c.get("sharedPayloadLocator"))
            .and_then(Value::as_i64)
            == Some(1))
    }

    pub async fn changes(&self, since: Option<i64>, cancel: &CancellationToken) -> Result<i64> {
        let path = match since {
            Some(rev) => format!("{CHANGES_PATH}?since={rev}"),
            None => CHANGES_PATH.to_string(),
        };
        let url = self.endpoint.join(&path)?;
        let resp = self
            .send(Method::GET, url, None, None, LONG_POLL_BUDGET, cancel)
            .await?;
        Self::check_resp(resp.status())?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(since.unwrap_or(0));
        }
        let bytes = read_bytes_bounded(
            resp,
            REQUEST_MAX_BYTES,
            LONG_POLL_BUDGET,
            cancel,
            "共享信令超过大小限制。",
        )
        .await?;
        let json: Value = serde_json::from_slice(&bytes)?;
        json.get("revision")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow::anyhow!("共享信令缺少 revision。"))
    }

    pub async fn read_content_manifest(
        &self,
        item_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<AssistantManifest>> {
        validate_item_id(item_id)?;
        let url = self.dav_url(&["assistant", &self.conversation_id, item_id, "manifest.json"], false)?;
        let Some(manifest) = self
            .read_json::<AssistantManifest>(url, LOCATOR_MAX_BYTES * 4, cancel)
            .await?
        else {
            return Ok(None);
        };
        let valid = manifest.validate()?;
        if valid.target_device_id.is_some() || valid.id != item_id {
            bail!("共享记录与目录不一致。");
        }
        Ok(Some(valid))
    }

    pub async fn publish_content(
        &self,
        message: &AssistantManifest,
        payload_path: Option<&Path>,
        progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let valid = message.validate()?;
        if valid.target_device_id.is_some() {
            bail!("私聊条目不能发布到共享会话。");
        }
        if let Some(existing) = self.read_content_manifest(&valid.id, cancel).await? {
            if !existing.same_message(&valid) {
                bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
            }
            return Ok(());
        }
        self.content
            .publish_assistant(&self.conversation_id, &valid, payload_path, progress, cancel)
            .await?;
        Ok(())
    }

    async fn commit_located_manifest(
        &self,
        message: &AssistantManifest,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.public_only()?;
        let valid = message.validate()?;
        let Some(locator) = self.read_locator(&valid.id, cancel).await? else {
            bail!("发布共享条目前必须先提交附件定位记录。");
        };
        if !valid.same_message(&locator.message) {
            bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
        }
        if let Some(existing) = self.read_content_manifest(&valid.id, cancel).await? {
            if !existing.same_message(&valid) {
                bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
            }
            return Ok(());
        }
        self.ensure_collections(&["assistant", &self.conversation_id, &valid.id], cancel)
            .await?;
        let url = self.dav_url(&["assistant", &self.conversation_id, &valid.id, "manifest.json"], false)?;
        self.put_json(url, &valid, LOCATOR_MAX_BYTES, cancel).await
    }

    pub async fn has_public_copy(&self, item_id: &str, cancel: &CancellationToken) -> Result<bool> {
        self.public_only()?;
        validate_item_id(item_id)?;
        let url = self.dav_url(&[LOCATOR_ROOT, &self.conversation_id, item_id, "public-copy.json"], false)?;
        let Some(completion) = self
            .read_json::<SharedPublicCopyCompletion>(url, REQUEST_MAX_BYTES, cancel)
            .await?
        else {
            return Ok(false);
        };
        if completion.version != 1 || completion.item_id != item_id {
            bail!("公网附件副本记录与目录不一致或格式无效。");
        }
        Ok(true)
    }

    pub async fn publish_public_copy(
        &self,
        message: &AssistantManifest,
        payload_path: &Path,
        progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.public_only()?;
        let valid = message.validate()?;
        if valid.target_device_id.is_some() || valid.kind == AssistantItemKind::Text {
            bail!("文字消息没有附件副本。");
        }
        let existing = self.read_content_manifest(&valid.id, cancel).await?;
        if let Some(ref ex) = existing {
            if !ex.same_message(&valid) {
                bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
            }
        }
        if self.has_public_copy(&valid.id, cancel).await? {
            return Ok(());
        }
        if existing.is_some() && self.read_locator(&valid.id, cancel).await?.is_none() {
            return self.mark_public_copy(&valid.id, cancel).await;
        }
        self.ensure_collections(&["assistant", &self.conversation_id, &valid.id], cancel)
            .await?;
        let file = tokio::fs::File::open(payload_path).await?;
        if file.metadata().await?.len() as i64 != valid.size {
            bail!("待发副本长度与条目记录不符。");
        }
        let payload_url = self.dav_url(&["assistant", &self.conversation_id, &valid.id, "payload"], false)?;
        let builder = self
            .http
            .put(payload_url)
            .header(AUTHORIZATION, self.authorization.clone());
        let resp = send_streaming_request(
            builder,
            file,
            Some(valid.size),
            Duration::from_secs(30),
            progress,
            cancel,
        )
        .await?;
        Self::check_resp(resp.status())?;
        let manifest_url = self.dav_url(&["assistant", &self.conversation_id, &valid.id, "manifest.json"], false)?;
        self.put_json(manifest_url, &valid, LOCATOR_MAX_BYTES, cancel)
            .await?;
        self.mark_public_copy(&valid.id, cancel).await
    }

    async fn mark_public_copy(&self, item_id: &str, cancel: &CancellationToken) -> Result<()> {
        self.ensure_collections(&[LOCATOR_ROOT, &self.conversation_id, item_id], cancel)
            .await?;
        let url = self.dav_url(&[LOCATOR_ROOT, &self.conversation_id, item_id, "public-copy.json"], false)?;
        let record = SharedPublicCopyCompletion {
            version: 1,
            item_id: item_id.to_string(),
            committed_at: Utc::now(),
        };
        self.put_json(url, &record, REQUEST_MAX_BYTES, cancel).await
    }

    pub async fn download_content(
        &self,
        message: &AssistantManifest,
        directory: &Path,
        progress: Option<&(dyn Fn(i64, i64) + Send + Sync)>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf> {
        let valid = message.validate()?;
        if valid.kind == AssistantItemKind::Text {
            bail!("文字消息没有附件。");
        }
        tokio::fs::create_dir_all(directory).await?;
        let tmp = partial_path(directory)?;
        let res: Result<PathBuf> = async {
            let url = self.dav_url(&["assistant", &self.conversation_id, &valid.id, "payload"], false)?;
            let resp = self
                .send(Method::GET, url, None, None, Duration::from_secs(30), cancel)
                .await?;
            Self::check_resp(resp.status())?;
            let mut out = tokio::fs::File::create(&tmp).await?;
            download_to_writer(
                resp,
                &mut out,
                Some(valid.size),
                Duration::from_secs(60),
                progress,
                cancel,
            )
            .await?;
            out.sync_all().await?;
            drop(out);
            commit_file(&tmp, directory, valid.name.as_deref().unwrap_or("file"))
        }
        .await;
        if res.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        res
    }

    pub async fn read_locator(
        &self,
        item_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<SharedLocator>> {
        self.public_only()?;
        validate_item_id(item_id)?;
        let url = self.dav_url(&[LOCATOR_ROOT, &self.conversation_id, item_id, "manifest.json"], false)?;
        let Some(locator) = self
            .read_json::<SharedLocator>(url, LOCATOR_MAX_BYTES, cancel)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(locator.validate(Some(item_id))?))
    }

    pub async fn publish_locator(
        &self,
        locator: &SharedLocator,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.public_only()?;
        let valid = locator.validate(None)?;
        if let Some(existing) = self.read_locator(&valid.message.id, cancel).await? {
            if !valid.message.same_message(&existing.message) {
                bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
            }
            return Ok(());
        }
        self.ensure_collections(&[LOCATOR_ROOT, &self.conversation_id, &valid.message.id], cancel)
            .await?;
        let url = self.dav_url(
            &[LOCATOR_ROOT, &self.conversation_id, &valid.message.id, "manifest.json"],
            false,
        )?;
        self.put_json(url, &valid, LOCATOR_MAX_BYTES, cancel).await
    }

    pub async fn request_public_copy(
        &self,
        item_id: &str,
        device_id: &str,
        reason: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.public_only()?;
        validate_item_id(item_id)?;
        validate_device_id(device_id)?;
        let record = SharedPublicCopyRequest {
            version: 1,
            item_id: item_id.to_string(),
            device_id: device_id.to_string(),
            requested_at: Utc::now(),
            reason: reason.to_string(),
        };
        record.validate(item_id, device_id)?;
        let file = format!("{device_id}.json");
        let url = self.dav_url(
            &[LOCATOR_ROOT, &self.conversation_id, item_id, "requests", &file],
            false,
        )?;
        if let Some(existing) = self
            .read_json::<SharedPublicCopyRequest>(url.clone(), REQUEST_MAX_BYTES, cancel)
            .await?
        {
            existing.validate(item_id, device_id)?;
            return Ok(());
        }
        self.ensure_collections(
            &[LOCATOR_ROOT, &self.conversation_id, item_id, "requests"],
            cancel,
        )
        .await?;
        self.put_json(url, &record, REQUEST_MAX_BYTES, cancel).await
    }

    pub async fn list_requests(
        &self,
        item_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<SharedPublicCopyRequest>> {
        self.public_only()?;
        validate_item_id(item_id)?;
        let names = self
            .list_names(
                &[LOCATOR_ROOT, &self.conversation_id, item_id, "requests"],
                cancel,
            )
            .await?;
        let mut items = Vec::new();
        for name in names
            .into_iter()
            .filter(|n| n.ends_with(".json"))
            .take(MAX_RECEIPTS_PER_ITEM)
        {
            let device = &name[..name.len() - 5];
            if validate_device_id(device).is_err() {
                continue;
            }
            let url = self.dav_url(
                &[LOCATOR_ROOT, &self.conversation_id, item_id, "requests", &name],
                false,
            )?;
            if let Ok(Some(req)) = self
                .read_json::<SharedPublicCopyRequest>(url, REQUEST_MAX_BYTES, cancel)
                .await
            {
                if req.validate(item_id, device).is_ok() {
                    items.push(req);
                }
            }
        }
        Ok(items)
    }

    async fn list_names(&self, segments: &[&str], cancel: &CancellationToken) -> Result<Vec<String>> {
        let url = self.dav_url(segments, true)?;
        let propfind = Method::from_bytes(b"PROPFIND")?;
        let resp = self
            .send(
                propfind,
                url.clone(),
                None,
                Some("1"),
                Duration::from_secs(30),
                cancel,
            )
            .await?;
        if matches!(resp.status(), StatusCode::NOT_FOUND | StatusCode::CONFLICT) {
            return Ok(Vec::new());
        }
        Self::check_resp(resp.status())?;
        let bytes = read_bytes_bounded(
            resp,
            LISTING_MAX_BYTES,
            Duration::from_secs(30),
            cancel,
            "共享信令超过大小限制。",
        )
        .await?;
        let xml = String::from_utf8(bytes)?;
        let entries = parse_multistatus(&xml)?;
        let prefix = url.path();
        let mut names = HashSet::new();
        for entry in entries {
            let Ok(resolved) = url.join(&entry.href) else {
                continue;
            };
            if resolved.scheme() != url.scheme() || resolved.origin() != url.origin() {
                continue;
            }
            let path = resolved.path().trim_end_matches('/');
            let Some(rest) = path.strip_prefix(prefix) else {
                continue;
            };
            let Ok(name) = percent_decode_strict(rest) else {
                continue;
            };
            if !name.is_empty() && !name.contains('/') && !name.contains('\\') {
                names.insert(name);
            }
        }
        let mut sorted: Vec<String> = names.into_iter().collect();
        sorted.sort();
        Ok(sorted)
    }

    async fn ensure_collections(
        &self,
        segments: &[&str],
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mkcol = Method::from_bytes(b"MKCOL")?;
        for len in 1..=segments.len() {
            let url = self.dav_url(&segments[..len], true)?;
            let resp = self
                .send(mkcol.clone(), url, None, None, Duration::from_secs(30), cancel)
                .await?;
            if resp.status() != StatusCode::METHOD_NOT_ALLOWED {
                Self::check_resp(resp.status())?;
            }
        }
        Ok(())
    }

    async fn read_json<T: serde::de::DeserializeOwned>(
        &self,
        url: Url,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<T>> {
        let resp = self
            .send(Method::GET, url, None, None, Duration::from_secs(30), cancel)
            .await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::check_resp(resp.status())?;
        let bytes = read_bytes_bounded(
            resp,
            max_bytes,
            Duration::from_secs(30),
            cancel,
            "共享信令超过大小限制。",
        )
        .await?;
        let parsed = serde_json::from_slice(&bytes)?;
        Ok(Some(parsed))
    }

    async fn put_json<T: serde::Serialize>(
        &self,
        url: Url,
        value: &T,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        if bytes.len() > max_bytes {
            bail!("共享信令超过大小限制。");
        }
        let resp = self
            .send(
                Method::PUT,
                url,
                Some(bytes),
                None,
                Duration::from_secs(30),
                cancel,
            )
            .await?;
        Self::check_resp(resp.status())
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
        depth: Option<&str>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Response> {
        let mut builder = self
            .http
            .request(method, url)
            .header(AUTHORIZATION, self.authorization.clone());
        if let Some(d) = depth {
            builder = builder.header("Depth", d);
        }
        if let Some(bytes) = body {
            builder = builder.body(bytes);
        }
        send_bounded(builder, timeout, cancel, "共享中转响应超时。").await
    }

    fn check_resp(status: StatusCode) -> Result<()> {
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(anyhow::Error::new(PublicRelayAuthError {
                message: "共享会话凭据被中转拒绝。".to_string(),
            }));
        }
        if !status.is_success() {
            return Err(anyhow::Error::new(RelayUnavailableError {
                status,
                message: format!("共享中转返回 HTTP {}", status.as_u16()),
            }));
        }
        Ok(())
    }
}

pub struct SharedLocatorTransfer {
    public: SharedLocatorClient,
    tail: SharedLocatorClient,
    copy_dir: PathBuf,
    copy_gate: Mutex<()>,
}

impl SharedLocatorTransfer {
    pub fn new(
        public: SharedLocatorClient,
        tail: SharedLocatorClient,
        copy_dir: PathBuf,
    ) -> Result<Self> {
        if public.route != SharedRelayRoute::Public
            || tail.route != SharedRelayRoute::Tail
            || public.conversation_id != tail.conversation_id
        {
            bail!("共享传输需要同一会话的公网和 Tail 中转。");
        }
        Ok(Self {
            public,
            tail,
            copy_dir,
            copy_gate: Mutex::new(()),
        })
    }

    pub async fn current_revision(&self, cancel: &CancellationToken) -> Result<i64> {
        self.public.changes(None, cancel).await
    }

    pub async fn locate(
        &self,
        item_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<SharedLocator>> {
        self.public.read_locator(item_id, cancel).await
    }

    pub async fn publish(
        &self,
        message: &AssistantManifest,
        payload_path: Option<&Path>,
        progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
        route_changed: &(dyn Fn(&str) + Send + Sync),
        cancel: &CancellationToken,
    ) -> Result<SharedPublishResult> {
        let valid = message.validate()?;
        if valid.target_device_id.is_some() {
            bail!("私聊条目不能发布到共享会话。");
        }
        self.public.register(cancel).await?;
        if valid.kind == AssistantItemKind::Text {
            self.public
                .publish_content(&valid, None, None, cancel)
                .await?;
            return Ok(SharedPublishResult {
                tail_stored: false,
                locator_published: false,
                public_stored: true,
            });
        }
        let payload = payload_path.ok_or_else(|| anyhow::anyhow!("附件条目缺少待发副本。"))?;
        if let Some(existing) = self.public.read_content_manifest(&valid.id, cancel).await? {
            if !existing.same_message(&valid) {
                bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
            }
            if self.public.has_public_copy(&valid.id, cancel).await?
                || self.public.read_locator(&valid.id, cancel).await?.is_none()
            {
                return Ok(SharedPublishResult {
                    tail_stored: false,
                    locator_published: false,
                    public_stored: true,
                });
            }
        }
        if !self.public.supports_payload_locator(cancel).await? {
            route_changed("public-relay");
            self.public
                .publish_public_copy(&valid, payload, progress, cancel)
                .await?;
            return Ok(SharedPublishResult {
                tail_stored: false,
                locator_published: false,
                public_stored: true,
            });
        }
        let tail_res: Result<()> = async {
            self.tail.register(cancel).await?;
            route_changed("tail-relay");
            self.tail
                .publish_content(&valid, Some(payload), progress.clone(), cancel)
                .await
        }
        .await;
        if let Err(err) = tail_res {
            if cancel.is_cancelled() || err.is::<PublicRelayAuthError>() {
                return Err(err);
            }
            route_changed("public-relay");
            self.public
                .publish_public_copy(&valid, payload, progress, cancel)
                .await?;
            return Ok(SharedPublishResult {
                tail_stored: false,
                locator_published: false,
                public_stored: true,
            });
        }
        let locator = SharedLocator {
            version: 1,
            message: valid.clone(),
            payload_route: crate::models::TAIL_PAYLOAD_ROUTE.to_string(),
        };
        self.public.publish_locator(&locator, cancel).await?;
        self.public.commit_located_manifest(&valid, cancel).await?;
        Ok(SharedPublishResult {
            tail_stored: true,
            locator_published: true,
            public_stored: false,
        })
    }

    pub async fn fetch(
        &self,
        locator: &SharedLocator,
        device_id: &str,
        directory: &Path,
        existing_path: Option<&Path>,
        progress: Option<&(dyn Fn(i64, i64) + Send + Sync)>,
        route_changed: &(dyn Fn(&str) + Send + Sync),
        cancel: &CancellationToken,
    ) -> Result<SharedReceiveResult> {
        let valid_loc = locator.validate(None)?;
        validate_device_id(device_id)?;
        self.public.register(cancel).await?;
        let msg = &valid_loc.message;
        if let Some(p) = existing_path {
            if p.exists() && p.metadata().map(|m| m.len() as i64).ok() == Some(msg.size) {
                return Ok(SharedReceiveResult {
                    path: Some(p.to_path_buf()),
                    waiting_for_public_copy: false,
                    error: None,
                });
            }
        }
        let public_msg = self.public.read_content_manifest(&msg.id, cancel).await?;
        if let Some(ref pm) = public_msg {
            if !pm.same_message(msg) {
                bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
            }
        }
        let mut tail_msg: Option<AssistantManifest> = None;
        let tail_probe = tokio::time::timeout(Duration::from_secs(4), async {
            self.tail.register(cancel).await?;
            self.tail.read_content_manifest(&msg.id, cancel).await
        })
        .await;
        if let Ok(Ok(Some(tm))) = tail_probe {
            if !tm.same_message(msg) {
                bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
            }
            tail_msg = Some(tm);
        }
        let mut downloaded: Option<PathBuf> = None;
        let mut reason = "tail-unreachable";
        if tail_msg.is_some() {
            route_changed("tail-relay");
            match self
                .tail
                .download_content(msg, directory, progress, cancel)
                .await
            {
                Ok(p) => downloaded = Some(p),
                Err(e) if cancel.is_cancelled() || e.is::<PublicRelayAuthError>() => {
                    return Err(e);
                }
                Err(_) => {
                    reason = "tail-unavailable";
                }
            }
        }
        if downloaded.is_none() {
            if public_msg.is_none() {
                self.public
                    .request_public_copy(&msg.id, device_id, reason, cancel)
                    .await?;
                return Ok(SharedReceiveResult {
                    path: None,
                    waiting_for_public_copy: true,
                    error: Some("Tail 附件暂不可用，等待发送设备提供公网副本。".to_string()),
                });
            }
            route_changed("public-relay");
            match self
                .public
                .download_content(msg, directory, progress, cancel)
                .await
            {
                Ok(p) => downloaded = Some(p),
                Err(e) if cancel.is_cancelled() || e.is::<PublicRelayAuthError>() => {
                    return Err(e);
                }
                Err(_) => {
                    self.public
                        .request_public_copy(&msg.id, device_id, reason, cancel)
                        .await?;
                    return Ok(SharedReceiveResult {
                        path: None,
                        waiting_for_public_copy: true,
                        error: Some("Tail 附件暂不可用，等待发送设备提供公网副本。".to_string()),
                    });
                }
            }
        }
        Ok(SharedReceiveResult {
            path: downloaded,
            waiting_for_public_copy: false,
            error: None,
        })
    }

    pub async fn serve_requests(
        &self,
        message: &AssistantManifest,
        sender_device_id: &str,
        local_payload: Option<&Path>,
        route_changed: &(dyn Fn(&str) + Send + Sync),
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let valid = message.validate()?;
        if valid.sender_device_id != validate_device_id(sender_device_id)? {
            bail!("第一版仅由原发送设备响应附件中转请求。");
        }
        let _guard = self.copy_gate.lock().await;
        self.public.register(cancel).await?;
        if let Some(existing) = self.public.read_content_manifest(&valid.id, cancel).await? {
            if !existing.same_message(&valid) {
                bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
            }
        }
        if self.public.has_public_copy(&valid.id, cancel).await? {
            return Ok(true);
        }
        let Some(locator) = self.public.read_locator(&valid.id, cancel).await? else {
            return Ok(false);
        };
        if !valid.same_message(&locator.message) {
            bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
        }
        let requests = self.public.list_requests(&valid.id, cancel).await?;
        if requests.is_empty() {
            return Ok(false);
        }
        let mut temp_file: Option<PathBuf> = None;
        let mut temp_dir: Option<PathBuf> = None;
        let payload_to_send = match local_payload {
            Some(p) if p.exists() => p.to_path_buf(),
            _ => {
                self.tail.register(cancel).await?;
                let tail_msg = self
                    .tail
                    .read_content_manifest(&valid.id, cancel)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("附件的 Tail 副本暂不可用，公网请求将保留等待重试。"))?;
                if !valid.same_message(&tail_msg) {
                    bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
                }
                let dir = self.copy_dir.join(&valid.id).join(new_id_hex_32()?);
                let dl = self.tail.download_content(&valid, &dir, None, cancel).await?;
                temp_file = Some(dl.clone());
                temp_dir = Some(dir);
                dl
            }
        };
        route_changed("public-relay");
        let pub_res = self
            .public
            .publish_public_copy(&valid, &payload_to_send, None, cancel)
            .await;
        if let Some(f) = temp_file {
            let _ = tokio::fs::remove_file(&f).await;
        }
        if let Some(d) = temp_dir {
            let _ = tokio::fs::remove_dir(&d).await;
        }
        pub_res?;
        Ok(true)
    }
}
