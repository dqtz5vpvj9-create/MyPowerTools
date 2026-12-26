//! Device-pairing deposit inbox client (`PublicInboxClient.cs` & PROTOCOL.md §6 parity).
//!
//! Enforces strict role separation (`Owner` vs `Deposit`), bounded retries on retryable relay
//! statuses (`503 inbox_not_ready`, `429`, `502`, `504`), strict percent-encoded `X-MPT-*`
//! metadata headers, redirect refusal, and typed error mapping.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Client, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::http_util::{
    basic_auth_header, build_no_redirect_client, download_to_writer, parse_retry_after,
    read_bytes_bounded, send_bounded, send_streaming_request,
};
use crate::models::{PublicInboxIdentity, PublicInboxItem, PublicInboxItemKind, PublicInboxPairing};
use crate::public_relay::{PRODUCTION_BASE_URL, TAIL_RELAY_BASE_URL};
use crate::redact::{format_iso_utc, parse_iso_timestamp, percent_decode_strict, percent_encode_strict};
use crate::validation::{
    is_lower_hex_32, validate_device_id, validate_file_name, validate_hex_key_64,
    validate_inbox_base_url, validate_optional_sender_name,
};

pub const INBOXES_PATH: &str = "/mpt/relay/v1/inboxes";
pub const ITEMS_PATH: &str = "/mpt/relay/v1/inboxes/items";
pub const INBOX_RELAY_TAIL: &str = "tail";
pub const INBOX_RELAY_PUBLIC: &str = "public";
pub const DEFAULT_FALLBACK_DELAY: Duration = Duration::from_secs(30);

const LONG_POLL_BUDGET: Duration = Duration::from_secs(35);
const REQUEST_BUDGET: Duration = Duration::from_secs(40);
const REGISTRATION_BUDGET: Duration = Duration::from_secs(20);
const MAX_LIST_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_SMALL_JSON_BYTES: usize = 64 * 1024;
const MAX_ERROR_JSON_BYTES: usize = 8 * 1024;
pub const MAX_PAGE_ITEMS: usize = 200;

#[derive(Debug, Clone)]
pub struct InboxRelay {
    pub id: String,
    pub address: Url,
}

pub fn default_inbox_relays(public_override: Option<&Url>) -> Result<Vec<InboxRelay>> {
    if let Some(ovr) = public_override {
        return Ok(vec![InboxRelay {
            id: INBOX_RELAY_PUBLIC.to_string(),
            address: ovr.clone(),
        }]);
    }
    Ok(vec![
        InboxRelay {
            id: INBOX_RELAY_TAIL.to_string(),
            address: Url::parse(TAIL_RELAY_BASE_URL)?,
        },
        InboxRelay {
            id: INBOX_RELAY_PUBLIC.to_string(),
            address: Url::parse(PRODUCTION_BASE_URL)?,
        },
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicInboxRole {
    Owner,
    Deposit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicInboxErrorKind {
    Auth,
    Permission,
    Request,
    NotFound,
    Conflict,
    QuotaTooLarge,
    QuotaSpace,
    Unavailable,
    Protocol,
    Other,
}

#[derive(Debug, Clone)]
pub struct PublicInboxError {
    pub kind: PublicInboxErrorKind,
    pub message: String,
    pub code: Option<String>,
    pub detail: Option<String>,
    pub status: Option<StatusCode>,
    pub retry_after: Option<Duration>,
    pub attempts: u32,
}

impl PublicInboxError {
    pub fn is_transient(&self) -> bool {
        self.kind == PublicInboxErrorKind::Unavailable
            || matches!(
                self.status,
                Some(
                    StatusCode::INTERNAL_SERVER_ERROR
                        | StatusCode::BAD_GATEWAY
                        | StatusCode::GATEWAY_TIMEOUT
                )
            )
    }

    pub fn is_not_found(&self) -> bool {
        self.kind == PublicInboxErrorKind::NotFound
    }

    pub fn is_auth(&self) -> bool {
        self.kind == PublicInboxErrorKind::Auth
    }
}

impl fmt::Display for PublicInboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for PublicInboxError {}

#[derive(Debug, Clone)]
pub struct PublicInboxRetryPolicy {
    pub max_attempts: u32,
    pub initial_delay: Duration,
    pub max_delay: Duration,
}

impl PublicInboxRetryPolicy {
    pub fn none() -> Self {
        Self {
            max_attempts: 1,
            initial_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(10),
        }
    }

    pub fn default_policy() -> Self {
        Self {
            max_attempts: 5,
            initial_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(10),
        }
    }

    fn effective_attempts(&self) -> u32 {
        self.max_attempts.max(1)
    }

    fn backoff(&self, attempt: u32) -> Duration {
        let factor = 1u64.checked_shl(attempt.saturating_sub(1)).unwrap_or(u64::MAX);
        let scaled = self
            .initial_delay
            .as_millis()
            .saturating_mul(factor as u128);
        let cap = self.max_delay.as_millis();
        Duration::from_millis(scaled.min(cap) as u64)
    }

    fn clamp(&self, delay: Duration) -> Duration {
        delay.min(self.max_delay)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PublicInboxRegistration {
    pub inbox_id: String,
    pub created: bool,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicInboxPage {
    pub revision: i64,
    pub items: Vec<PublicInboxItem>,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicInboxDepositResult {
    pub item_id: String,
    pub size: i64,
    pub revision: i64,
    pub duplicate: bool,
    pub attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicInboxPayload {
    pub item: PublicInboxItem,
    pub bytes: i64,
}

#[derive(Debug, Clone)]
pub struct PublicInboxDeposit {
    pub item_id: String,
    pub kind: PublicInboxItemKind,
    pub name: Option<String>,
    pub length: Option<i64>,
    pub sender_device_id: Option<String>,
    pub sender_name: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub target_device_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PublicInboxReceipt {
    pub item_id: String,
    #[serde(default)]
    pub saved: bool,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub saved_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub bytes: Option<i64>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub duplicate: bool,
}

impl PublicInboxReceipt {
    fn from_value(root: &Value) -> Result<Self> {
        let obj = root
            .as_object()
            .ok_or_else(|| protocol_err("收件箱回执不是 JSON 对象。"))?;
        let item_id = obj
            .get("itemId")
            .and_then(Value::as_str)
            .ok_or_else(|| protocol_err("收件箱响应缺少 itemId。"))?;
        if !is_lower_hex_32(item_id) {
            return Err(protocol_err(&format!(
                "回执的 itemId 不是 32 位小写十六进制：{item_id}"
            ))
            .into());
        }
        let bytes = match obj.get("bytes") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let n = v
                    .as_i64()
                    .ok_or_else(|| protocol_err("收件箱响应的 bytes 不是整数。"))?;
                if n < 0 {
                    return Err(protocol_err("回执的 bytes 不能为负数。").into());
                }
                Some(n)
            }
        };
        let size = match obj.get("size") {
            None | Some(Value::Null) => bytes.unwrap_or(0),
            Some(v) => {
                let n = v
                    .as_i64()
                    .ok_or_else(|| protocol_err("收件箱响应的 size 不是整数。"))?;
                if n < 0 {
                    return Err(protocol_err("回执的 size 不能为负数。").into());
                }
                n
            }
        };
        let device_name = opt_string(obj, "deviceName")?;
        if let Some(ref dn) = device_name {
            if dn.is_empty()
                || dn.chars().count() > crate::validation::MAX_SENDER_NAME_CHARS
                || dn.chars().any(|c| (c as u32) < 32)
            {
                return Err(protocol_err("回执的设备名超过协议上限或含控制字符。").into());
            }
        }
        let saved_at = match opt_string(obj, "savedAt")? {
            Some(s) if !s.trim().is_empty() => Some(
                parse_iso_timestamp(&s)
                    .ok_or_else(|| protocol_err("收件箱响应的 savedAt 不是 ISO-8601 时间。"))?,
            ),
            _ => None,
        };
        Ok(Self {
            item_id: item_id.to_string(),
            saved: opt_bool(obj, "saved")?.unwrap_or(false),
            size,
            saved_at,
            bytes,
            device_id: opt_string(obj, "deviceId")?,
            device_name,
            duplicate: opt_bool(obj, "duplicate")?.unwrap_or(false),
        })
    }
}

pub struct PublicInboxClient {
    http: Client,
    role: PublicInboxRole,
    inbox_id: String,
    authorization: HeaderValue,
    owner_deposit_key: Option<String>,
    base_url: Url,
    retry: PublicInboxRetryPolicy,
}

impl PublicInboxClient {
    pub fn owner(
        identity: &PublicInboxIdentity,
        retry: Option<PublicInboxRetryPolicy>,
        base_url: Option<Url>,
    ) -> Result<Self> {
        validate_device_id(&identity.inbox_id)?;
        validate_hex_key_64(&identity.owner_key, "收件箱密钥必须是 64 位十六进制字符。")?;
        validate_hex_key_64(&identity.deposit_key, "收件箱密钥必须是 64 位十六进制字符。")?;
        if identity.owner_key.eq_ignore_ascii_case(&identity.deposit_key) {
            bail!("ownerKey 与 depositKey 必须是两个独立的随机值。");
        }
        let base = match base_url {
            Some(u) => u,
            None => Url::parse(PRODUCTION_BASE_URL)?,
        };
        validate_inbox_base_url(&base)?;
        let owner_lower = identity.owner_key.to_ascii_lowercase();
        let auth = basic_auth_header(&identity.inbox_id, &owner_lower)?;
        let http = build_no_redirect_client(Duration::from_secs(4), false)?;
        Ok(Self {
            http,
            role: PublicInboxRole::Owner,
            inbox_id: identity.inbox_id.clone(),
            authorization: auth,
            owner_deposit_key: Some(identity.deposit_key.to_ascii_lowercase()),
            base_url: base,
            retry: retry.unwrap_or_else(PublicInboxRetryPolicy::default_policy),
        })
    }

    pub fn deposit(
        pairing: &PublicInboxPairing,
        retry: Option<PublicInboxRetryPolicy>,
        base_url: Option<Url>,
    ) -> Result<Self> {
        validate_device_id(&pairing.inbox_id)?;
        validate_hex_key_64(&pairing.deposit_key, "收件箱密钥必须是 64 位十六进制字符。")?;
        let base = match base_url {
            Some(u) => u,
            None => Url::parse(PRODUCTION_BASE_URL)?,
        };
        validate_inbox_base_url(&base)?;
        let deposit_lower = pairing.deposit_key.to_ascii_lowercase();
        let auth = basic_auth_header(&pairing.inbox_id, &deposit_lower)?;
        let http = build_no_redirect_client(Duration::from_secs(4), false)?;
        Ok(Self {
            http,
            role: PublicInboxRole::Deposit,
            inbox_id: pairing.inbox_id.clone(),
            authorization: auth,
            owner_deposit_key: None,
            base_url: base,
            retry: retry.unwrap_or_else(PublicInboxRetryPolicy::default_policy),
        })
    }

    pub fn role(&self) -> PublicInboxRole {
        self.role
    }

    pub fn inbox_id(&self) -> &str {
        &self.inbox_id
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    fn require_owner(&self, op: &str) -> Result<()> {
        if self.role != PublicInboxRole::Owner {
            bail!("{op} 需要 ownerKey 收件箱实例；当前实例只有投递密钥。");
        }
        Ok(())
    }

    fn require_deposit(&self, op: &str) -> Result<()> {
        if self.role != PublicInboxRole::Deposit {
            bail!("{op} 需要投递密钥实例；owner 凭据不能投递。");
        }
        Ok(())
    }

    pub async fn register(&self, cancel: &CancellationToken) -> Result<PublicInboxRegistration> {
        self.require_owner("register")?;
        let payload = serde_json::to_vec(&json!({
            "depositKey": self.owner_deposit_key.as_deref().unwrap_or(""),
        }))?;
        let (status, json, code, detail, retry_after, attempts) = self
            .call_json(
                Method::POST,
                INBOXES_PATH,
                Some(payload),
                "注册收件箱",
                REGISTRATION_BUDGET,
                MAX_SMALL_JSON_BYTES,
                false,
                cancel,
            )
            .await?;
        if status.is_client_error() || status.is_server_error() {
            return Err(map_status_error(
                status,
                "注册收件箱",
                code,
                detail,
                retry_after,
                self.role,
                attempts,
            )
            .into());
        }
        let root = json.ok_or_else(|| protocol_err("注册收件箱：服务器没有返回 JSON。"))?;
        Ok(PublicInboxRegistration {
            inbox_id: root
                .get("inboxId")
                .and_then(Value::as_str)
                .unwrap_or(&self.inbox_id)
                .to_string(),
            created: root
                .get("created")
                .and_then(Value::as_bool)
                .unwrap_or(status == StatusCode::CREATED),
            revision: root.get("revision").and_then(Value::as_i64).unwrap_or(0),
        })
    }

    pub async fn poll(
        &self,
        since: Option<i64>,
        limit: Option<usize>,
        cancel: &CancellationToken,
    ) -> Result<PublicInboxPage> {
        self.require_owner("poll")?;
        if let Some(s) = since {
            if s < 0 {
                bail!("since 不能为负数。");
            }
        }
        let mut query = String::new();
        if let Some(s) = since {
            query.push_str(&format!("?since={s}"));
        }
        if let Some(l) = limit {
            let clamped = l.clamp(1, MAX_PAGE_ITEMS);
            query.push(if query.is_empty() { '?' } else { '&' });
            query.push_str(&format!("limit={clamped}"));
        }
        let path = format!("{ITEMS_PATH}{query}");
        let budget = if since.is_some() {
            LONG_POLL_BUDGET
        } else {
            REQUEST_BUDGET
        };
        let (status, json, code, detail, retry_after, attempts) = self
            .call_json(
                Method::GET,
                &path,
                None,
                "读取收件箱条目",
                budget,
                MAX_LIST_JSON_BYTES,
                false,
                cancel,
            )
            .await?;
        if status == StatusCode::NO_CONTENT {
            return Ok(PublicInboxPage {
                revision: since.unwrap_or(0),
                items: Vec::new(),
                has_more: false,
            });
        }
        if status.is_client_error() || status.is_server_error() {
            return Err(map_status_error(
                status,
                "读取收件箱条目",
                code,
                detail,
                retry_after,
                self.role,
                attempts,
            )
            .into());
        }
        let root = json.ok_or_else(|| protocol_err("读取收件箱条目：服务器没有返回 JSON。"))?;
        parse_page(&root)
    }

    pub async fn head(
        &self,
        item_id: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicInboxItem> {
        self.require_owner("head")?;
        ensure_item_id(item_id)?;
        let url = self.base_url.join(&format!("{ITEMS_PATH}/{item_id}"))?;
        let resp = send_bounded(
            self.http
                .head(url)
                .header(AUTHORIZATION, self.authorization.clone())
                .header(ACCEPT, "application/json"),
            REQUEST_BUDGET,
            cancel,
            "读取收件箱条目信息超时。",
        )
        .await?;
        throw_if_redirect(resp.status(), "读取收件箱条目信息")?;
        if resp.status() != StatusCode::OK {
            return Err(build_error_from_response(
                resp,
                "读取收件箱条目信息",
                self.role,
                cancel,
            )
            .await
            .into());
        }
        item_from_headers(resp.headers(), resp.content_length(), item_id)
    }

    pub async fn download<W: AsyncWrite + Unpin>(
        &self,
        item_id: &str,
        writer: &mut W,
        cancel: &CancellationToken,
    ) -> Result<PublicInboxPayload> {
        self.require_owner("download")?;
        ensure_item_id(item_id)?;
        let url = self.base_url.join(&format!("{ITEMS_PATH}/{item_id}"))?;
        let resp = send_bounded(
            self.http
                .get(url)
                .header(AUTHORIZATION, self.authorization.clone())
                .header(ACCEPT, "application/json"),
            REQUEST_BUDGET,
            cancel,
            "下载收件箱条目超时，请检查公网连接后重试。",
        )
        .await
        .map_err(|e| {
            if cancel.is_cancelled() {
                e
            } else {
                anyhow::Error::new(PublicInboxError {
                    kind: PublicInboxErrorKind::Unavailable,
                    message: format!("下载收件箱条目失败：无法连接中转服务：{e}"),
                    code: None,
                    detail: None,
                    status: None,
                    retry_after: None,
                    attempts: 1,
                })
            }
        })?;
        throw_if_redirect(resp.status(), "下载收件箱条目")?;
        if resp.status() != StatusCode::OK {
            return Err(
                build_error_from_response(resp, "下载收件箱条目", self.role, cancel)
                    .await
                    .into(),
            );
        }
        let item = item_from_headers(resp.headers(), resp.content_length(), item_id)?;
        let declared = resp.content_length().map(|l| l as i64);
        let copied = download_to_writer(
            resp,
            writer,
            declared,
            REQUEST_BUDGET,
            None,
            cancel,
        )
        .await?;
        Ok(PublicInboxPayload { item, bytes: copied })
    }

    pub async fn acknowledge(
        &self,
        item_id: &str,
        bytes: i64,
        saved_at: Option<DateTime<Utc>>,
        device_id: Option<&str>,
        device_name: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<PublicInboxReceipt> {
        self.require_owner("acknowledge")?;
        ensure_item_id(item_id)?;
        if bytes < 0 {
            bail!("bytes 不能为负数。");
        }
        if let Some(d) = device_id {
            validate_device_id(d)?;
        }
        validate_optional_sender_name(device_name)?;
        let saved = saved_at.unwrap_or_else(Utc::now);
        let mut body = serde_json::Map::new();
        body.insert("itemId".to_string(), json!(item_id));
        body.insert("savedAt".to_string(), json!(format_iso_utc(saved)));
        body.insert("bytes".to_string(), json!(bytes));
        if let Some(d) = device_id {
            body.insert("deviceId".to_string(), json!(d));
        }
        if let Some(dn) = device_name {
            body.insert("deviceName".to_string(), json!(dn));
        }
        let payload = serde_json::to_vec(&Value::Object(body))?;
        let path = format!("{ITEMS_PATH}/{item_id}/receipt");
        let (status, json, code, detail, retry_after, attempts) = self
            .call_json(
                Method::POST,
                &path,
                Some(payload),
                "写入投递回执",
                REQUEST_BUDGET,
                MAX_SMALL_JSON_BYTES,
                false,
                cancel,
            )
            .await?;
        if status.is_client_error() || status.is_server_error() {
            return Err(map_status_error(
                status,
                "写入投递回执",
                code,
                detail,
                retry_after,
                self.role,
                attempts,
            )
            .into());
        }
        let root = json.ok_or_else(|| protocol_err("写入投递回执：服务器没有返回 JSON。"))?;
        PublicInboxReceipt::from_value(&root)
    }

    pub async fn delete_item(&self, item_id: &str, cancel: &CancellationToken) -> Result<()> {
        self.require_owner("delete_item")?;
        ensure_item_id(item_id)?;
        let path = format!("{ITEMS_PATH}/{item_id}");
        let (status, _, code, detail, retry_after, attempts) = self
            .call_json(
                Method::DELETE,
                &path,
                None,
                "删除收件箱条目",
                REQUEST_BUDGET,
                MAX_ERROR_JSON_BYTES,
                false,
                cancel,
            )
            .await?;
        if status == StatusCode::NO_CONTENT || status.is_success() {
            return Ok(());
        }
        Err(map_status_error(
            status,
            "删除收件箱条目",
            code,
            detail,
            retry_after,
            self.role,
            attempts,
        )
        .into())
    }

    pub async fn get_receipt(
        &self,
        item_id: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicInboxReceipt> {
        ensure_item_id(item_id)?;
        let path = format!("{ITEMS_PATH}/{item_id}/receipt");
        let (status, json, code, detail, retry_after, attempts) = self
            .call_json(
                Method::GET,
                &path,
                None,
                "查询投递回执",
                REQUEST_BUDGET,
                MAX_SMALL_JSON_BYTES,
                false,
                cancel,
            )
            .await?;
        if status.is_client_error() || status.is_server_error() {
            return Err(map_status_error(
                status,
                "查询投递回执",
                code,
                detail,
                retry_after,
                self.role,
                attempts,
            )
            .into());
        }
        let root = json.ok_or_else(|| protocol_err("查询投递回执：服务器没有返回 JSON。"))?;
        PublicInboxReceipt::from_value(&root)
    }

    pub async fn deposit_file(
        &self,
        item_id: &str,
        file_path: &Path,
        display_name: Option<&str>,
        sender_device_id: Option<&str>,
        sender_name: Option<&str>,
        created_at: Option<DateTime<Utc>>,
        target_device_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<PublicInboxDepositResult> {
        let len = tokio::fs::metadata(file_path).await?.len() as i64;
        let name = display_name
            .map(String::from)
            .or_else(|| {
                file_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(String::from)
            });
        let deposit = PublicInboxDeposit {
            item_id: item_id.to_string(),
            kind: PublicInboxItemKind::File,
            name,
            length: Some(len),
            sender_device_id: sender_device_id.map(String::from),
            sender_name: sender_name.map(String::from),
            created_at,
            target_device_id: target_device_id.map(String::from),
        };
        let path_owned = file_path.to_path_buf();
        self.deposit_with_opener(&deposit, self.retry.clone(), cancel, || {
            let p = path_owned.clone();
            async move {
                let f = tokio::fs::File::open(p).await?;
                Ok(Box::new(f) as Box<dyn AsyncRead + Unpin + Send>)
            }
        })
        .await
    }

    pub async fn deposit_text(
        &self,
        item_id: &str,
        text: &str,
        sender_device_id: Option<&str>,
        sender_name: Option<&str>,
        created_at: Option<DateTime<Utc>>,
        target_device_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<PublicInboxDepositResult> {
        let bytes = text.as_bytes().to_vec();
        let deposit = PublicInboxDeposit {
            item_id: item_id.to_string(),
            kind: PublicInboxItemKind::Text,
            name: None,
            length: Some(bytes.len() as i64),
            sender_device_id: sender_device_id.map(String::from),
            sender_name: sender_name.map(String::from),
            created_at,
            target_device_id: target_device_id.map(String::from),
        };
        let arc_bytes = Arc::new(bytes);
        self.deposit_with_opener(&deposit, self.retry.clone(), cancel, || {
            let b = Arc::clone(&arc_bytes);
            async move {
                Ok(Box::new(std::io::Cursor::new(b.as_ref().clone()))
                    as Box<dyn AsyncRead + Unpin + Send>)
            }
        })
        .await
    }

    async fn deposit_with_opener<F, Fut>(
        &self,
        deposit: &PublicInboxDeposit,
        policy: PublicInboxRetryPolicy,
        cancel: &CancellationToken,
        mut open: F,
    ) -> Result<PublicInboxDepositResult>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<Box<dyn AsyncRead + Unpin + Send>>>,
    {
        self.require_deposit("deposit")?;
        validate_deposit(deposit)?;
        let attempts_limit = policy.effective_attempts();
        let url = self
            .base_url
            .join(&format!("{ITEMS_PATH}/{}", deposit.item_id))?;
        let mut attempt = 1u32;
        loop {
            let reader = open().await?;
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, self.authorization.clone());
            headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            apply_deposit_headers(&mut headers, deposit)?;
            let builder = self.http.put(url.clone()).headers(headers);
            let send_res = send_streaming_request(
                builder,
                reader,
                deposit.length,
                REQUEST_BUDGET,
                None,
                cancel,
            )
            .await;
            let resp = match send_res {
                Ok(r) => r,
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err(err);
                    }
                    if attempt < attempts_limit {
                        let delay = policy.clamp(policy.backoff(attempt));
                        tokio::select! {
                            _ = cancel.cancelled() => bail!("操作已取消。"),
                            _ = tokio::time::sleep(delay) => {}
                        }
                        attempt += 1;
                        continue;
                    }
                    return Err(PublicInboxError {
                        kind: PublicInboxErrorKind::Unavailable,
                        message: format!("投递到收件箱失败：无法连接中转服务：{err}"),
                        code: None,
                        detail: None,
                        status: None,
                        retry_after: None,
                        attempts: attempt,
                    }
                    .into());
                }
            };
            throw_if_redirect(resp.status(), "投递到收件箱")?;
            let retry_after = parse_retry_after(&resp);
            let status = resp.status();
            if attempt < attempts_limit && is_retryable_status(status) {
                let delay = policy.clamp(retry_after.unwrap_or_else(|| policy.backoff(attempt)));
                tokio::select! {
                    _ = cancel.cancelled() => bail!("操作已取消。"),
                    _ = tokio::time::sleep(delay) => {}
                }
                attempt += 1;
                continue;
            }
            let (json, code, detail) =
                read_json_envelope(resp, MAX_SMALL_JSON_BYTES, "投递到收件箱", REQUEST_BUDGET, cancel)
                    .await?;
            if status == StatusCode::CREATED || status == StatusCode::OK {
                let root = json.ok_or_else(|| protocol_err("投递到收件箱：服务器没有返回 JSON。"))?;
                let item_id = root
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or(&deposit.item_id);
                if !is_lower_hex_32(item_id) {
                    return Err(protocol_err(&format!("投递结果里的 itemId 非法：{item_id}")).into());
                }
                let size = root
                    .get("size")
                    .and_then(Value::as_i64)
                    .or(deposit.length)
                    .unwrap_or(0);
                if size < 0 {
                    return Err(protocol_err("投递结果里的 size 不能为负数。").into());
                }
                return Ok(PublicInboxDepositResult {
                    item_id: item_id.to_string(),
                    size,
                    revision: root.get("revision").and_then(Value::as_i64).unwrap_or(0),
                    duplicate: root
                        .get("duplicate")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    attempts: attempt,
                });
            }
            return Err(map_status_error(
                status,
                "投递到收件箱",
                code,
                detail,
                retry_after,
                self.role,
                attempt,
            )
            .into());
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_json(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        operation: &str,
        budget: Duration,
        max_bytes: usize,
        retryable: bool,
        cancel: &CancellationToken,
    ) -> Result<(
        StatusCode,
        Option<Value>,
        Option<String>,
        Option<String>,
        Option<Duration>,
        u32,
    )> {
        let url = self.base_url.join(path)?;
        let attempts_limit = if retryable {
            self.retry.effective_attempts()
        } else {
            1
        };
        let mut attempt = 1u32;
        loop {
            let mut builder = self
                .http
                .request(method.clone(), url.clone())
                .header(AUTHORIZATION, self.authorization.clone())
                .header(ACCEPT, "application/json");
            if let Some(ref payload) = body {
                builder = builder
                    .header(CONTENT_TYPE, "application/json; charset=utf-8")
                    .body(payload.clone());
            }
            let send_res = send_bounded(
                builder,
                budget,
                cancel,
                &format!("{operation}超时（{} 秒预算），请检查公网连接后重试。", budget.as_secs()),
            )
            .await;
            let resp = match send_res {
                Ok(r) => r,
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err(err);
                    }
                    if attempt < attempts_limit {
                        let delay = self.retry.clamp(self.retry.backoff(attempt));
                        tokio::select! {
                            _ = cancel.cancelled() => bail!("操作已取消。"),
                            _ = tokio::time::sleep(delay) => {}
                        }
                        attempt += 1;
                        continue;
                    }
                    return Err(PublicInboxError {
                        kind: PublicInboxErrorKind::Unavailable,
                        message: format!("{operation}失败：{err}"),
                        code: None,
                        detail: None,
                        status: None,
                        retry_after: None,
                        attempts: attempt,
                    }
                    .into());
                }
            };
            throw_if_redirect(resp.status(), operation)?;
            let retry_after = parse_retry_after(&resp);
            let status = resp.status();
            if retryable && attempt < attempts_limit && is_retryable_status(status) {
                let delay = self
                    .retry
                    .clamp(retry_after.unwrap_or_else(|| self.retry.backoff(attempt)));
                tokio::select! {
                    _ = cancel.cancelled() => bail!("操作已取消。"),
                    _ = tokio::time::sleep(delay) => {}
                }
                attempt += 1;
                continue;
            }
            let (json, code, detail) =
                read_json_envelope(resp, max_bytes, operation, budget, cancel).await?;
            return Ok((status, json, code, detail, retry_after, attempt));
        }
    }
}

fn ensure_item_id(item_id: &str) -> Result<()> {
    if !is_lower_hex_32(item_id) {
        return Err(PublicInboxError {
            kind: PublicInboxErrorKind::Request,
            message: "条目 id 必须是 32 位小写十六进制（128 bit 随机值）。".to_string(),
            code: None,
            detail: None,
            status: Some(StatusCode::BAD_REQUEST),
            retry_after: None,
            attempts: 1,
        }
        .into());
    }
    Ok(())
}

fn validate_deposit(deposit: &PublicInboxDeposit) -> Result<()> {
    ensure_item_id(&deposit.item_id)?;
    if let Some(len) = deposit.length {
        if len < 0 {
            bail!("条目长度不能为负数。");
        }
    }
    if deposit.kind == PublicInboxItemKind::Text {
        if deposit.name.is_some() {
            bail!("文本条目不应带文件名。");
        }
        if deposit.length == Some(0) {
            bail!("文本条目不能为空。");
        }
    } else {
        validate_file_name(deposit.name.as_deref().unwrap_or(""))?;
    }
    validate_optional_sender_name(deposit.sender_name.as_deref())?;
    if let Some(ref s) = deposit.sender_device_id {
        validate_device_id(s)?;
    }
    if let Some(ref t) = deposit.target_device_id {
        validate_device_id(t)?;
    }
    Ok(())
}

fn apply_deposit_headers(headers: &mut HeaderMap, deposit: &PublicInboxDeposit) -> Result<()> {
    headers.insert("X-MPT-Kind", HeaderValue::from_static(deposit.kind.to_wire()));
    if let Some(ref name) = deposit.name {
        headers.insert(
            "X-MPT-Name",
            HeaderValue::from_str(&percent_encode_strict(name))?,
        );
    }
    if let Some(ref sid) = deposit.sender_device_id {
        headers.insert(
            "X-MPT-Sender-Id",
            HeaderValue::from_str(&percent_encode_strict(sid))?,
        );
    }
    if let Some(ref sname) = deposit.sender_name {
        headers.insert(
            "X-MPT-Sender-Name",
            HeaderValue::from_str(&percent_encode_strict(sname))?,
        );
    }
    if let Some(created) = deposit.created_at {
        headers.insert(
            "X-MPT-Created-At",
            HeaderValue::from_str(&format_iso_utc(created))?,
        );
    }
    if let Some(ref target) = deposit.target_device_id {
        headers.insert(
            "X-MPT-Target-Device-Id",
            HeaderValue::from_str(&percent_encode_strict(target))?,
        );
    }
    Ok(())
}

fn item_from_headers(
    headers: &HeaderMap,
    content_length: Option<u64>,
    fallback_item_id: &str,
) -> Result<PublicInboxItem> {
    let hdr = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let item_id = hdr("x-mpt-item-id").unwrap_or(fallback_item_id);
    if !is_lower_hex_32(item_id) {
        return Err(protocol_err(&format!("条目响应的 X-MPT-Item-Id 非法：{item_id}")).into());
    }
    let kind_text = hdr("x-mpt-kind").unwrap_or("file");
    let kind = PublicInboxItemKind::parse_wire(kind_text)
        .ok_or_else(|| protocol_err(&format!("条目响应的 X-MPT-Kind 非法：{kind_text}")))?;
    let name = match hdr("x-mpt-name") {
        Some(v) => Some(percent_decode_strict(v).map_err(|e| protocol_err(&e.to_string()))?),
        None => None,
    };
    if kind == PublicInboxItemKind::Text {
        if name.is_some() {
            return Err(protocol_err("条目响应给文本条目带了文件名。").into());
        }
    } else {
        validate_file_name(name.as_deref().unwrap_or(""))
            .map_err(|e| protocol_err(&format!("条目响应的文件名不可用：{e}")))?;
    }
    let size = match hdr("x-mpt-size") {
        Some(raw) => {
            let s = raw
                .parse::<i64>()
                .map_err(|_| protocol_err(&format!("条目响应的 X-MPT-Size 非法：{raw}")))?;
            if s < 0 {
                return Err(protocol_err(&format!("条目响应的 X-MPT-Size 非法：{raw}")).into());
            }
            s
        }
        None => content_length.unwrap_or(0) as i64,
    };
    let created_at = match hdr("x-mpt-created-at") {
        Some(raw) => {
            let decoded = percent_decode_strict(raw).map_err(|e| protocol_err(&e.to_string()))?;
            Some(
                parse_iso_timestamp(&decoded)
                    .ok_or_else(|| protocol_err("条目响应的 X-MPT-Created-At 不是 ISO-8601 时间。"))?,
            )
        }
        None => None,
    };
    let sender_device_id = match hdr("x-mpt-sender-id") {
        Some(v) => Some(percent_decode_strict(v).map_err(|e| protocol_err(&e.to_string()))?),
        None => None,
    };
    let sender_name = match hdr("x-mpt-sender-name") {
        Some(v) => Some(percent_decode_strict(v).map_err(|e| protocol_err(&e.to_string()))?),
        None => None,
    };
    let target_device_id = match hdr("x-mpt-target-device-id") {
        Some(v) => Some(percent_decode_strict(v).map_err(|e| protocol_err(&e.to_string()))?),
        None => None,
    };
    Ok(PublicInboxItem {
        item_id: item_id.to_string(),
        kind,
        name,
        size,
        created_at,
        sender_device_id,
        sender_name,
        target_device_id,
    })
}

fn parse_page(root: &Value) -> Result<PublicInboxPage> {
    let obj = root
        .as_object()
        .ok_or_else(|| protocol_err("收件箱列表响应不是 JSON 对象。"))?;
    let revision = obj
        .get("revision")
        .and_then(Value::as_i64)
        .ok_or_else(|| protocol_err("收件箱列表响应缺少 revision。"))?;
    let arr = obj
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| protocol_err("收件箱列表响应缺少 items 数组。"))?;
    if arr.len() > MAX_PAGE_ITEMS {
        return Err(protocol_err(&format!(
            "收件箱列表返回了超过 {MAX_PAGE_ITEMS} 条条目，拒绝继续解析。"
        ))
        .into());
    }
    let mut items = Vec::with_capacity(arr.len());
    for entry in arr {
        let item: PublicInboxItem = serde_json::from_value(entry.clone())
            .map_err(|e| protocol_err(&format!("收件箱条目解析失败：{e}")))?;
        item.validate()
            .map_err(|e| protocol_err(&e.to_string()))?;
        items.push(item);
    }
    Ok(PublicInboxPage {
        revision,
        items,
        has_more: opt_bool(obj, "hasMore")?.unwrap_or(false),
    })
}

async fn read_json_envelope(
    resp: Response,
    max_bytes: usize,
    operation: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(Option<Value>, Option<String>, Option<String>)> {
    if resp.status() == StatusCode::NO_CONTENT {
        return Ok((None, None, None));
    }
    let bytes = read_bytes_bounded(
        resp,
        max_bytes,
        timeout,
        cancel,
        &format!("{operation}：服务器响应超过 {max_bytes} 字节上限，拒绝继续读取。"),
    )
    .await
    .map_err(|e| {
        if e.to_string().contains("上限") {
            anyhow::Error::new(protocol_err(&e.to_string()))
        } else {
            e
        }
    })?;
    if bytes.is_empty() {
        return Ok((None, None, None));
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(val) => {
            if !val.is_object() {
                return Err(protocol_err(&format!("{operation}：服务器响应不是 JSON 对象。")).into());
            }
            let code = val.get("error").and_then(Value::as_str).map(String::from);
            let detail = val
                .get("detail")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(s, 512));
            Ok((Some(val), code, detail))
        }
        Err(_) => {
            let preview = String::from_utf8_lossy(&bytes);
            Ok((None, None, Some(truncate_chars(&preview, 200))))
        }
    }
}

async fn build_error_from_response(
    resp: Response,
    operation: &str,
    role: PublicInboxRole,
    cancel: &CancellationToken,
) -> PublicInboxError {
    let status = resp.status();
    let retry_after = parse_retry_after(&resp);
    let (_, code, detail) =
        read_json_envelope(resp, MAX_ERROR_JSON_BYTES, operation, REQUEST_BUDGET, cancel)
            .await
            .unwrap_or((None, None, None));
    map_status_error(status, operation, code, detail, retry_after, role, 1)
}

fn map_status_error(
    status: StatusCode,
    operation: &str,
    code: Option<String>,
    detail: Option<String>,
    retry_after: Option<Duration>,
    role: PublicInboxRole,
    attempts: u32,
) -> PublicInboxError {
    let hint = detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("（服务器：{s}）"))
        .unwrap_or_default();
    let named = code
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("{s}: "))
        .unwrap_or_default();
    let (kind, message) = match status.as_u16() {
        400 => (
            PublicInboxErrorKind::Request,
            format!("{operation}的参数不被中转服务接受：{named}{hint}"),
        ),
        401 => (
            PublicInboxErrorKind::Auth,
            if role == PublicInboxRole::Deposit {
                "配对码里的投递密钥与服务器不一致，请让收件设备重新出示配对码。".to_string()
            } else {
                "收件箱 owner 密钥与服务器不一致，无法继续使用这个收件箱。".to_string()
            },
        ),
        403 => (
            PublicInboxErrorKind::Permission,
            if role == PublicInboxRole::Deposit {
                "投递密钥只能投递和查询自己那一条回执，不能列出、读取内容或写回执。".to_string()
            } else {
                "该操作需要投递密钥，owner 凭据不能用于投递。".to_string()
            },
        ),
        404 => (
            PublicInboxErrorKind::NotFound,
            format!("{operation}失败：收件箱里没有这个条目（可能已被删除，或 itemId 不属于本收件箱）。"),
        ),
        409 => (
            PublicInboxErrorKind::Conflict,
            if code.as_deref() == Some("deposit_key_locked") {
                "该收件箱已经用另一个投递密钥注册；旧配对码仍然有效，请让收件设备重新出示配对码。".to_string()
            } else {
                "同一条目 id 已经存在且内容不同，请换一个新的 itemId 重试。".to_string()
            },
        ),
        413 => (
            PublicInboxErrorKind::QuotaTooLarge,
            "文件超过中转单文件上限，无法投递。".to_string(),
        ),
        429 => (
            PublicInboxErrorKind::Unavailable,
            "操作过于频繁（HTTP 429），请稍后重试。".to_string(),
        ),
        503 => (
            PublicInboxErrorKind::Unavailable,
            if code.as_deref() == Some("inbox_not_ready") {
                "收件端还没有注册这个收件箱（HTTP 503），稍后会自动重试。".to_string()
            } else {
                "中转服务暂时不可用（HTTP 503），请稍后重试。".to_string()
            },
        ),
        507 => (
            PublicInboxErrorKind::QuotaSpace,
            "中转空间不足，请先在收件设备上清理已接收的文件。".to_string(),
        ),
        n => (
            PublicInboxErrorKind::Other,
            format!("{operation}失败：中转服务返回 HTTP {n}。{hint}"),
        ),
    };
    PublicInboxError {
        kind,
        message,
        code,
        detail,
        status: Some(status),
        retry_after,
        attempts,
    }
}

fn protocol_err(message: &str) -> PublicInboxError {
    PublicInboxError {
        kind: PublicInboxErrorKind::Protocol,
        message: message.to_string(),
        code: None,
        detail: None,
        status: None,
        retry_after: None,
        attempts: 1,
    }
}

fn throw_if_redirect(status: StatusCode, operation: &str) -> Result<()> {
    if (300..400).contains(&status.as_u16()) {
        return Err(protocol_err(&format!(
            "{operation}被中转服务要求重定向；为避免把收件箱凭据发给第三方，客户端拒绝跟随重定向。"
        ))
        .into());
    }
    Ok(())
}

fn is_retryable_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::BAD_GATEWAY
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn opt_string(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(protocol_err(&format!("收件箱响应的 {key} 不是字符串。")).into()),
    }
}

fn opt_bool(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<bool>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(protocol_err(&format!("收件箱响应的 {key} 不是布尔值。")).into()),
    }
}

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}
