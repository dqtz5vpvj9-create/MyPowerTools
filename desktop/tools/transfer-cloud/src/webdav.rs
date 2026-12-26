//! WebDAV relay client (`OpenListClient`) and assistant conversation DAV layout.
//!
//! Layout:
//! - Legacy relay: `<root>/<recipient>/<uuid>/payload` and `ready.json`
//! - Assistant: `<root>/assistant/<conversationId>/<itemId>/{payload,manifest.json,receipts/<deviceId>.json}`
//!
//! Automatic HTTP redirects are disabled: redirect hops never carry the `Authorization` header,
//! and foreign plain-HTTP redirects are rejected outright.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, Method, Response, StatusCode};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::http_util::{
    build_no_redirect_client, basic_auth_header, download_to_writer, read_bytes_bounded,
    send_bounded, send_streaming_request,
};
use crate::models::{
    AssistantItemKind, AssistantManifest, AssistantReceipt, CloudFile,
};
use crate::redact::{encode_path_segment, new_item_id, parse_http_date};
use crate::validation::{
    MAX_RECEIPTS_PER_ITEM, commit_file, is_any_hex_32, partial_path, same_authority,
    validate_device_id, validate_item_id, validate_webdav_url,
};
use crate::xml::parse_multistatus;

const ASSISTANT_ROOT: &str = "assistant";
const MANIFEST_NAME: &str = "manifest.json";
const PAYLOAD_NAME: &str = "payload";
const RECEIPTS_NAME: &str = "receipts";
const MAX_XML_BYTES: usize = 4 * 1024 * 1024;
const MAX_JSON_BYTES: usize = 256 * 1024;

/// Typed error distinguishing HTTP 401/403/429/5xx relay unavailability from other I/O failures.
#[derive(Debug, Clone)]
pub struct RelayUnavailableError {
    pub status: StatusCode,
    pub message: String,
}

impl fmt::Display for RelayUnavailableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RelayUnavailableError {}

#[derive(Debug, Clone)]
pub struct AssistantListRequest {
    pub limit: usize,
    pub known_item_ids: Vec<String>,
    pub cursor: Option<String>,
}

impl AssistantListRequest {
    pub const DEFAULT_LIMIT: usize = 50;
    pub const MAX_LIMIT: usize = 200;
}

impl Default for AssistantListRequest {
    fn default() -> Self {
        Self {
            limit: Self::DEFAULT_LIMIT,
            known_item_ids: Vec::new(),
            cursor: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AssistantPage {
    pub items: Vec<AssistantManifest>,
    pub invalid_item_ids: Vec<String>,
    pub has_more: bool,
    pub discovered_count: usize,
    pub next_cursor: Option<String>,
}

#[derive(Clone)]
pub struct OpenListClient {
    http: Client,
    root: Url,
    authorization: HeaderValue,
    response_headers_timeout: Duration,
}

impl OpenListClient {
    pub fn new(webdav_directory: &str, username: &str, password: &str) -> Result<Self> {
        let normalized = format!("{}/", webdav_directory.trim_end_matches('/'));
        let root = validate_webdav_url(&normalized)?;
        let authorization = basic_auth_header(username, password)?;
        let http = build_no_redirect_client(Duration::from_secs(20), false)?;
        Ok(Self {
            http,
            root,
            authorization,
            response_headers_timeout: Duration::from_secs(30),
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.response_headers_timeout = timeout;
        self
    }

    pub fn root(&self) -> &Url {
        &self.root
    }

    fn url(&self, segments: &[&str], trailing_slash: bool) -> Result<Url> {
        let mut path = segments
            .iter()
            .map(|s| encode_path_segment(s))
            .collect::<Vec<_>>()
            .join("/");
        if trailing_slash && !path.is_empty() {
            path.push('/');
        }
        Ok(self.root.join(&path)?)
    }

    async fn request(
        &self,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
        depth: Option<&str>,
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
        send_bounded(
            builder,
            self.response_headers_timeout,
            cancel,
            "传输长时间没有进展，请检查连接。",
        )
        .await
    }

    fn check_status(status: StatusCode) -> Result<()> {
        if status.is_success() {
            return Ok(());
        }
        let message = format!(
            "OpenList 返回 HTTP {}。请检查地址、网盘挂载和账号权限。",
            status.as_u16()
        );
        if matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
        ) || status.is_server_error()
        {
            return Err(anyhow::Error::new(RelayUnavailableError { status, message }));
        }
        bail!("{message}");
    }

    /// Follows up to 5 HTTP redirects WITHOUT forwarding `Authorization`.
    /// Rejects scheme downgrades, foreign plain-HTTP redirects, and credentials in `Location`.
    async fn follow_download(
        &self,
        initial: Response,
        cancel: &CancellationToken,
    ) -> Result<Response> {
        let mut current = initial;
        for hop in 0..=5 {
            let status = current.status().as_u16();
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                return Ok(current);
            }
            if hop == 5 {
                bail!("网盘下载重定向次数过多。");
            }
            let location = current
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow::anyhow!("缺少下载地址。"))?;
            let next = resolve_download_redirect(&self.root, current.url(), location)?;
            drop(current);
            // Fresh request deliberately omits Authorization header.
            let builder = self.http.get(next);
            current = send_bounded(
                builder,
                self.response_headers_timeout,
                cancel,
                "下载服务器尚未响应，稍后自动重试。",
            )
            .await?;
        }
        unreachable!()
    }

    pub async fn check(&self, cancel: &CancellationToken) -> Result<()> {
        let propfind = Method::from_bytes(b"PROPFIND")?;
        let resp = self
            .request(propfind, self.root.clone(), None, Some("0"), cancel)
            .await?;
        Self::check_status(resp.status())
    }

    async fn mkcol(&self, url: Url, cancel: &CancellationToken) -> Result<()> {
        let mkcol = Method::from_bytes(b"MKCOL")?;
        let resp = self.request(mkcol, url, None, None, cancel).await?;
        if resp.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Ok(());
        }
        Self::check_status(resp.status())
    }

    /// Uploads a file to `<root>/<recipient>/<id>/payload` and publishes `ready.json` last.
    pub async fn upload(
        &self,
        path: &Path,
        recipient: &str,
        sender: &str,
        progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
        cancel: &CancellationToken,
    ) -> Result<CloudFile> {
        validate_device_id(recipient)?;
        let raw_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let name = crate::validation::validate_file_name(raw_name)?;
        self.check(cancel).await?;
        self.mkcol(self.url(&[recipient], true)?, cancel).await?;
        let id = new_item_id()?;
        self.mkcol(self.url(&[recipient, &id], true)?, cancel)
            .await?;
        let file = tokio::fs::File::open(path).await?;
        let len = file.metadata().await?.len() as i64;
        let item = CloudFile {
            version: 1,
            id: id.clone(),
            name,
            size: len,
            sender: sender.to_string(),
            created_at: Utc::now(),
        };
        let payload_url = self.url(&[recipient, &id, PAYLOAD_NAME], false)?;
        let builder = self
            .http
            .put(payload_url)
            .header(AUTHORIZATION, self.authorization.clone());
        let resp = send_streaming_request(
            builder,
            file,
            Some(len),
            self.response_headers_timeout,
            progress,
            cancel,
        )
        .await?;
        Self::check_status(resp.status())?;

        // Publish ready.json only after the payload is fully accepted.
        let manifest_bytes = serde_json::to_vec(&item)?;
        let ready_url = self.url(&[recipient, &id, "ready.json"], false)?;
        let pub_resp = self
            .request(Method::PUT, ready_url, Some(manifest_bytes), None, cancel)
            .await?;
        Self::check_status(pub_resp.status())?;
        Ok(item)
    }

    pub async fn list(&self, recipient: &str, cancel: &CancellationToken) -> Result<Vec<CloudFile>> {
        validate_device_id(recipient)?;
        let propfind = Method::from_bytes(b"PROPFIND")?;
        let resp = self
            .request(propfind, self.url(&[recipient], true)?, None, Some("1"), cancel)
            .await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        Self::check_status(resp.status())?;
        let xml_bytes = read_bytes_bounded(
            resp,
            MAX_XML_BYTES,
            self.response_headers_timeout,
            cancel,
            "网盘目录响应超过大小上限。",
        )
        .await?;
        let xml_text = String::from_utf8(xml_bytes).context("网盘目录 XML 不是有效 UTF-8。")?;
        let entries = parse_multistatus(&xml_text)?;
        let mut results = Vec::new();
        let mut seen = HashSet::new();
        for entry in entries {
            let Ok(resolved) = self.root.join(&entry.href) else {
                continue;
            };
            let last_seg = resolved
                .path()
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("");
            let Ok(id) = crate::redact::percent_decode_strict(last_seg) else {
                continue;
            };
            if !is_any_hex_32(&id) || !seen.insert(id.clone()) {
                continue;
            }
            let ready_url = self.url(&[recipient, &id, "ready.json"], false)?;
            let initial = self
                .request(Method::GET, ready_url, None, None, cancel)
                .await?;
            if initial.status() == StatusCode::NOT_FOUND {
                continue;
            }
            let final_resp = self.follow_download(initial, cancel).await?;
            Self::check_status(final_resp.status())?;
            let bytes = read_bytes_bounded(
                final_resp,
                MAX_JSON_BYTES,
                self.response_headers_timeout,
                cancel,
                "网盘收件记录过大。",
            )
            .await?;
            let item: CloudFile = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("网盘收件记录无效。"))?;
            if item.version != 1 || item.id != id {
                bail!("网盘收件记录无效。");
            }
            item.validate()?;
            results.push(item);
        }
        results.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(results)
    }

    pub async fn download(
        &self,
        recipient: &str,
        file: &CloudFile,
        directory: &Path,
        progress: Option<&(dyn Fn(i64, i64) + Send + Sync)>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf> {
        validate_device_id(recipient)?;
        file.validate()?;
        tokio::fs::create_dir_all(directory).await?;
        let tmp = partial_path(directory)?;
        let res: Result<PathBuf> = async {
            let url = self.url(&[recipient, &file.id, PAYLOAD_NAME], false)?;
            let initial = self.request(Method::GET, url, None, None, cancel).await?;
            let resp = self.follow_download(initial, cancel).await?;
            Self::check_status(resp.status())?;
            let mut out = tokio::fs::File::create(&tmp).await?;
            download_to_writer(
                resp,
                &mut out,
                Some(file.size),
                Duration::from_secs(60),
                progress,
                cancel,
            )
            .await?;
            out.sync_all().await?;
            drop(out);
            commit_file(&tmp, directory, &file.name)
        }
        .await;
        if res.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        res
    }

    // ---- assistant conversation WebDAV namespace -----------------------------------------------

    async fn assistant_ensure_conversation(
        &self,
        conversation_id: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.mkcol(self.url(&[ASSISTANT_ROOT], true)?, cancel)
            .await?;
        self.mkcol(self.url(&[ASSISTANT_ROOT, conversation_id], true)?, cancel)
            .await?;
        Ok(())
    }

    async fn assistant_read_manifest(
        &self,
        conversation_id: &str,
        item_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<AssistantManifest>> {
        let url = self.url(&[ASSISTANT_ROOT, conversation_id, item_id, MANIFEST_NAME], false)?;
        let initial = self.request(Method::GET, url, None, None, cancel).await?;
        if initial.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = self.follow_download(initial, cancel).await?;
        Self::check_status(resp.status())?;
        let bytes = read_bytes_bounded(
            resp,
            MAX_JSON_BYTES,
            self.response_headers_timeout,
            cancel,
            "助手条目记录超过大小上限。",
        )
        .await?;
        let manifest: AssistantManifest = serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("助手条目 JSON 无效：{e}"))?;
        if manifest.id != item_id {
            bail!("助手条目记录与目录不一致。");
        }
        Ok(Some(manifest.validate()?))
    }

    pub async fn publish_assistant(
        &self,
        conversation_id: &str,
        manifest: &AssistantManifest,
        payload_path: Option<&Path>,
        progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
        cancel: &CancellationToken,
    ) -> Result<AssistantManifest> {
        validate_device_id(conversation_id)?;
        let valid = manifest.validate()?;
        let is_text = valid.kind == AssistantItemKind::Text;
        if !is_text && payload_path.is_none() {
            bail!("附件条目发布时必须提供待发副本。");
        }
        if is_text && payload_path.is_some() {
            bail!("文本条目不需要 payload。");
        }
        if let Some(p) = payload_path {
            if !p.exists() {
                bail!("找不到待发副本：{}", p.display());
            }
        }
        self.assistant_ensure_conversation(conversation_id, cancel)
            .await?;
        self.mkcol(
            self.url(&[ASSISTANT_ROOT, conversation_id, &valid.id], true)?,
            cancel,
        )
        .await?;

        if let Ok(Some(existing)) = self
            .assistant_read_manifest(conversation_id, &valid.id, cancel)
            .await
        {
            if !existing.same_message(&valid) {
                bail!("中转上已存在同 id 但内容不同的条目：{}。", valid.id);
            }
            return Ok(existing);
        }

        if let Some(p) = payload_path {
            let file = tokio::fs::File::open(p).await?;
            let actual_len = file.metadata().await?.len() as i64;
            if actual_len != valid.size {
                bail!("待发副本长度与条目记录不符。");
            }
            let url = self.url(&[ASSISTANT_ROOT, conversation_id, &valid.id, PAYLOAD_NAME], false)?;
            let builder = self
                .http
                .put(url)
                .header(AUTHORIZATION, self.authorization.clone());
            let uploaded = send_streaming_request(
                builder,
                file,
                Some(valid.size),
                self.response_headers_timeout,
                progress,
                cancel,
            )
            .await?;
            Self::check_status(uploaded.status())?;
        }

        let manifest_bytes = serde_json::to_vec(&valid)?;
        let url = self.url(&[ASSISTANT_ROOT, conversation_id, &valid.id, MANIFEST_NAME], false)?;
        let published = self
            .request(Method::PUT, url, Some(manifest_bytes), None, cancel)
            .await?;
        Self::check_status(published.status())?;
        Ok(valid)
    }

    pub async fn list_assistant(
        &self,
        conversation_id: &str,
        req: &AssistantListRequest,
        cancel: &CancellationToken,
    ) -> Result<AssistantPage> {
        validate_device_id(conversation_id)?;
        let limit = req.limit.clamp(1, AssistantListRequest::MAX_LIMIT);
        let known: HashSet<&str> = req.known_item_ids.iter().map(String::as_str).collect();
        let collection = self.url(&[ASSISTANT_ROOT, conversation_id], true)?;
        let propfind = Method::from_bytes(b"PROPFIND")?;
        let resp = self
            .request(propfind, collection.clone(), None, Some("1"), cancel)
            .await?;
        if matches!(resp.status(), StatusCode::NOT_FOUND | StatusCode::CONFLICT) {
            return Ok(AssistantPage {
                items: Vec::new(),
                invalid_item_ids: Vec::new(),
                has_more: false,
                discovered_count: 0,
                next_cursor: None,
            });
        }
        Self::check_status(resp.status())?;
        let xml_bytes = read_bytes_bounded(
            resp,
            MAX_XML_BYTES,
            self.response_headers_timeout,
            cancel,
            "助手列表 XML 超过大小上限。",
        )
        .await?;
        let xml_text = String::from_utf8(xml_bytes).context("助手列表 XML 不是有效 UTF-8。")?;
        let entries = parse_multistatus(&xml_text)?;
        let self_path = collection.path().trim_end_matches('/');
        let mut candidates: Vec<(String, Option<DateTime<Utc>>)> = Vec::new();
        let mut seen = HashSet::new();
        for entry in entries {
            let Ok(resolved) = self.root.join(&entry.href) else {
                continue;
            };
            let path = resolved.path().trim_end_matches('/');
            if path == self_path {
                continue;
            }
            let seg = path.rsplit('/').next().unwrap_or("");
            let Ok(id) = crate::redact::percent_decode_strict(seg) else {
                continue;
            };
            if !is_any_hex_32(&id) || !seen.insert(id.clone()) {
                continue;
            }
            let modified = entry.getlastmodified.as_deref().and_then(parse_http_date);
            candidates.push((id, modified));
        }
        candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let start = if let Some(ref cursor) = req.cursor {
            candidates
                .iter()
                .position(|(id, _)| id == cursor)
                .map(|i| i + 1)
                .unwrap_or(0)
        } else {
            0
        };

        let mut items = Vec::new();
        let mut invalid = Vec::new();
        let mut last = None;
        let mut scanned = 0usize;
        let mut has_more = false;
        for (id, _) in &candidates[start..] {
            if known.contains(id.as_str()) {
                continue;
            }
            if scanned >= limit {
                has_more = true;
                break;
            }
            scanned += 1;
            last = Some(id.clone());
            match self
                .assistant_read_manifest(conversation_id, id, cancel)
                .await
            {
                Ok(Some(manifest)) => items.push(manifest),
                Ok(None) => {}
                Err(err) => {
                    if err.is::<RelayUnavailableError>() || cancel.is_cancelled() {
                        return Err(err);
                    }
                    let msg = err.to_string();
                    if msg.contains("JSON") {
                        // Truncated/unreadable JSON is retried next round rather than permanently marked known.
                        continue;
                    }
                    invalid.push(id.clone());
                }
            }
        }
        Ok(AssistantPage {
            items,
            invalid_item_ids: invalid,
            has_more,
            discovered_count: candidates.len(),
            next_cursor: if has_more { last } else { None },
        })
    }

    pub async fn download_assistant(
        &self,
        conversation_id: &str,
        manifest: &AssistantManifest,
        directory: &Path,
        progress: Option<&(dyn Fn(i64, i64) + Send + Sync)>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf> {
        validate_device_id(conversation_id)?;
        let valid = manifest.validate()?;
        if valid.kind == AssistantItemKind::Text {
            bail!("文本条目不需要下载。");
        }
        tokio::fs::create_dir_all(directory).await?;
        let tmp = partial_path(directory)?;
        let res: Result<PathBuf> = async {
            let url = self.url(&[ASSISTANT_ROOT, conversation_id, &valid.id, PAYLOAD_NAME], false)?;
            let initial = self.request(Method::GET, url, None, None, cancel).await?;
            let resp = self.follow_download(initial, cancel).await?;
            Self::check_status(resp.status())?;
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

    pub async fn write_assistant_receipt(
        &self,
        conversation_id: &str,
        receipt: &AssistantReceipt,
        cancel: &CancellationToken,
    ) -> Result<AssistantReceipt> {
        validate_device_id(conversation_id)?;
        receipt.validate(None)?;
        self.assistant_ensure_conversation(conversation_id, cancel)
            .await?;
        self.mkcol(
            self.url(&[ASSISTANT_ROOT, conversation_id, &receipt.item_id], true)?,
            cancel,
        )
        .await?;
        self.mkcol(
            self.url(
                &[ASSISTANT_ROOT, conversation_id, &receipt.item_id, RECEIPTS_NAME],
                true,
            )?,
            cancel,
        )
        .await?;
        let file_name = format!("{}.json", receipt.device_id);
        let url = self.url(
            &[
                ASSISTANT_ROOT,
                conversation_id,
                &receipt.item_id,
                RECEIPTS_NAME,
                &file_name,
            ],
            false,
        )?;
        let bytes = serde_json::to_vec(receipt)?;
        let resp = self
            .request(Method::PUT, url, Some(bytes), None, cancel)
            .await?;
        Self::check_status(resp.status())?;
        Ok(receipt.clone())
    }

    pub async fn list_assistant_receipts(
        &self,
        conversation_id: &str,
        item_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<AssistantReceipt>> {
        validate_device_id(conversation_id)?;
        validate_item_id(item_id)?;
        let propfind = Method::from_bytes(b"PROPFIND")?;
        let url = self.url(&[ASSISTANT_ROOT, conversation_id, item_id, RECEIPTS_NAME], true)?;
        let resp = self
            .request(propfind, url, None, Some("1"), cancel)
            .await?;
        if matches!(resp.status(), StatusCode::NOT_FOUND | StatusCode::CONFLICT) {
            return Ok(Vec::new());
        }
        Self::check_status(resp.status())?;
        let xml_bytes = read_bytes_bounded(
            resp,
            MAX_XML_BYTES,
            self.response_headers_timeout,
            cancel,
            "回执列表 XML 超过大小上限。",
        )
        .await?;
        let xml_text = String::from_utf8(xml_bytes).context("回执列表 XML 不是有效 UTF-8。")?;
        let entries = parse_multistatus(&xml_text)?;
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        for entry in entries {
            let Ok(resolved) = self.root.join(&entry.href) else {
                continue;
            };
            let seg = resolved
                .path()
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("");
            let Ok(name) = crate::redact::percent_decode_strict(seg) else {
                continue;
            };
            if name.len() <= 5 || !name[name.len() - 5..].eq_ignore_ascii_case(".json") {
                continue;
            }
            let device = &name[..name.len() - 5];
            if validate_device_id(device).is_err() || !seen.insert(name.clone()) {
                continue;
            }
            names.push(name);
        }
        names.sort();

        let mut receipts: HashMap<String, AssistantReceipt> = HashMap::new();
        for name in names.into_iter().take(MAX_RECEIPTS_PER_ITEM) {
            let file_url = self.url(
                &[ASSISTANT_ROOT, conversation_id, item_id, RECEIPTS_NAME, &name],
                false,
            )?;
            let initial = self
                .request(Method::GET, file_url, None, None, cancel)
                .await?;
            if initial.status() == StatusCode::NOT_FOUND {
                continue;
            }
            let file_resp = self.follow_download(initial, cancel).await?;
            Self::check_status(file_resp.status())?;
            let bytes = read_bytes_bounded(
                file_resp,
                MAX_JSON_BYTES,
                self.response_headers_timeout,
                cancel,
                "回执记录过大。",
            )
            .await?;
            let Ok(receipt) = serde_json::from_slice::<AssistantReceipt>(&bytes) else {
                continue;
            };
            if receipt.validate(Some(item_id)).is_err() {
                continue;
            }
            let replace = receipts
                .get(&receipt.device_id)
                .is_none_or(|prev| receipt.saved_at > prev.saved_at);
            if replace {
                receipts.insert(receipt.device_id.clone(), receipt);
            }
        }
        let mut out: Vec<AssistantReceipt> = receipts.into_values().collect();
        out.sort_by_key(|r| r.saved_at);
        Ok(out)
    }
}

fn resolve_download_redirect(root: &Url, current: &Url, location: &str) -> Result<Url> {
    let next = current.join(location)?;
    if !next.username().is_empty() || next.password().is_some() {
        bail!("网盘下载重定向地址不能包含账号信息。");
    }
    match next.scheme() {
        "https" => Ok(next),
        "http"
            if root.scheme() == "http"
                && current.scheme() == "http"
                && same_authority(&next, root) =>
        {
            Ok(next)
        }
        _ => bail!("网盘下载重定向必须使用 HTTPS。"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = crate::redact::new_id_hex_32().unwrap();
            let path = std::env::temp_dir().join(format!("mpt-webdav-{label}-{id}"));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct ServerHandle {
        port: u16,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for ServerHandle {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    type TestResp = (u16, &'static str, Vec<(&'static str, String)>, &'static [u8]);

    async fn serve_redirects<F>(make_handler: impl FnOnce(u16) -> F) -> ServerHandle
    where
        F: Fn(&str, &str) -> TestResp + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = Arc::new(make_handler(port));
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let _ = handle_test_conn(stream, h).await;
                });
            }
        });
        ServerHandle { port, task }
    }

    async fn handle_test_conn<F>(mut stream: TcpStream, handler: Arc<F>) -> std::io::Result<()>
    where
        F: Fn(&str, &str) -> TestResp + Send + Sync + 'static,
    {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if buf.len() > 64 * 1024 {
                return Ok(());
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]);
        let path = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let (status, reason, headers, body) = handler(path, &head);
        let mut resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        stream.write_all(resp.as_bytes()).await?;
        if !body.is_empty() {
            stream.write_all(body).await?;
        }
        stream.flush().await
    }

    fn has_authorization_header(head: &str) -> bool {
        head.lines().skip(1).any(|line| {
            line.split_once(':')
                .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("authorization"))
        })
    }

    #[tokio::test]
    async fn download_redirect_rejects_scheme_downgrade() {
        let https_root = Url::parse("https://a:443/dav/").unwrap();
        let https_current = Url::parse("https://a:443/dav/dev/id/payload").unwrap();
        let https_cdn = Url::parse("https://cdn.example.test/step1").unwrap();
        let local_root = Url::parse("http://127.0.0.1:15244/dav/").unwrap();
        let local_current = Url::parse("http://127.0.0.1:15244/dav/dev/id/payload").unwrap();
        let tail_root = Url::parse("http://mpt-relay.tail.lixinrui000.cn/mpt/relay/dav/").unwrap();
        let tail_current =
            Url::parse("http://mpt-relay.tail.lixinrui000.cn/mpt/relay/dav/dev/id/payload")
                .unwrap();

        // Scheme downgrade to same host and port (443) must be rejected.
        for location in ["http://a:443/blob", "http://A:443/blob", "http://a/blob"] {
            let err = resolve_download_redirect(&https_root, &https_current, location)
                .unwrap_err()
                .to_string();
            assert!(err.contains("HTTPS"), "unexpected error for {location}: {err}");
        }
        let err = resolve_download_redirect(&https_root, &https_cdn, "http://a:443/blob")
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTPS"));

        // Multi-hop downgrade from an HTTPS hop back to local HTTP root must be rejected.
        let err = resolve_download_redirect(&local_root, &https_cdn, "http://127.0.0.1:15244/blob")
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTPS"));

        // Foreign plain HTTP and non-HTTP(S) schemes must be rejected.
        for location in [
            "http://127.0.0.1:15245/blob",
            "http://foreign.example.test/blob",
            "file:///etc/passwd",
            "ftp://127.0.0.1:15244/blob",
        ] {
            let err = resolve_download_redirect(&local_root, &local_current, location)
                .unwrap_err()
                .to_string();
            assert!(err.contains("HTTPS"), "unexpected error for {location}: {err}");
        }

        // Credentials in Location must be rejected, including same-authority targets.
        for (root, current, location) in [
            (&https_root, &https_current, "https://user:pass@a:443/blob"),
            (&https_root, &https_current, "https://user:pass@cdn.example.test/blob"),
            (&https_root, &https_current, "//user:pass@a:443/blob"),
            (&local_root, &local_current, "http://user:pass@127.0.0.1:15244/blob"),
            (&local_root, &local_current, "http://user@127.0.0.1:15244/blob"),
            (&local_root, &local_current, "http://:pass@127.0.0.1:15244/blob"),
            (&local_root, &local_current, "//user:pass@127.0.0.1:15244/blob"),
        ] {
            let err = resolve_download_redirect(root, current, location)
                .unwrap_err()
                .to_string();
            assert!(err.contains("账号"), "unexpected error for {location}: {err}");
        }

        // Trusted HTTP local/tail same-origin and HTTPS redirects (including queries and `@` in
        // path/query) remain allowed.
        assert_eq!(
            resolve_download_redirect(&https_root, &https_current, "https://cdn.example.test/b?s=1")
                .unwrap()
                .as_str(),
            "https://cdn.example.test/b?s=1"
        );
        assert_eq!(
            resolve_download_redirect(&local_root, &local_current, "https://cdn.example.test/b?s=1")
                .unwrap()
                .as_str(),
            "https://cdn.example.test/b?s=1"
        );
        assert_eq!(
            resolve_download_redirect(&local_root, &local_current, "/blob/ok")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:15244/blob/ok"
        );
        assert_eq!(
            resolve_download_redirect(
                &local_root,
                &local_current,
                "http://127.0.0.1:15244/dav/@team/file?owner=a@b.test"
            )
            .unwrap()
            .as_str(),
            "http://127.0.0.1:15244/dav/@team/file?owner=a@b.test"
        );
        assert_eq!(
            resolve_download_redirect(
                &tail_root,
                &tail_current,
                "http://mpt-relay.tail.lixinrui000.cn:80/blob"
            )
            .unwrap()
            .as_str(),
            "http://mpt-relay.tail.lixinrui000.cn/blob"
        );

        // End-to-end loopback check: local same-origin redirect strips Authorization, while
        // same-authority credentials and foreign plain HTTP are refused before requesting target.
        const PAYLOAD: &[u8] = b"redirected-ok";
        let foreign_hits = Arc::new(AtomicUsize::new(0));
        let f_hits = Arc::clone(&foreign_hits);
        let foreign = serve_redirects(move |_| {
            move |_: &str, _: &str| {
                f_hits.fetch_add(1, Ordering::SeqCst);
                (200, "OK", Vec::new(), b"stolen".as_slice())
            }
        })
        .await;
        let foreign_port = foreign.port;

        let creds_hits = Arc::new(AtomicUsize::new(0));
        let c_hits = Arc::clone(&creds_hits);
        let saw_auth_on_redirect = Arc::new(AtomicBool::new(false));
        let saw_auth = Arc::clone(&saw_auth_on_redirect);
        let relay = serve_redirects(move |relay_port| {
            move |path: &str, head: &str| match path {
                "/dav/dev/00000000000000000000000000000001/payload" => (
                    302,
                    "Found",
                    vec![("Location", "/blob/ok".to_string())],
                    b"".as_slice(),
                ),
                "/blob/ok" => {
                    if has_authorization_header(head) {
                        saw_auth.store(true, Ordering::SeqCst);
                    }
                    (200, "OK", Vec::new(), PAYLOAD)
                }
                "/dav/dev/00000000000000000000000000000002/payload" => (
                    302,
                    "Found",
                    vec![(
                        "Location",
                        format!("http://user:pass@127.0.0.1:{relay_port}/blob/creds"),
                    )],
                    b"".as_slice(),
                ),
                "/blob/creds" => {
                    c_hits.fetch_add(1, Ordering::SeqCst);
                    (200, "OK", Vec::new(), PAYLOAD)
                }
                "/dav/dev/00000000000000000000000000000003/payload" => (
                    302,
                    "Found",
                    vec![(
                        "Location",
                        format!("http://127.0.0.1:{foreign_port}/stolen"),
                    )],
                    b"".as_slice(),
                ),
                _ => (404, "Not Found", Vec::new(), b"".as_slice()),
            }
        })
        .await;

        let temp = TempDir::new("redirect-downgrade");
        let ok_dir = temp.0.join("ok");
        let bad_dir = temp.0.join("bad");
        let client = OpenListClient::new(
            &format!("http://127.0.0.1:{}/dav/", relay.port),
            "u",
            "secret-pw",
        )
        .unwrap();
        let cancel = CancellationToken::new();

        let make_file = |id: &str| CloudFile {
            version: 1,
            id: id.into(),
            name: "payload.bin".into(),
            size: PAYLOAD.len() as i64,
            sender: "s".into(),
            created_at: Utc::now(),
        };

        let saved = client
            .download(
                "dev",
                &make_file("00000000000000000000000000000001"),
                &ok_dir,
                None,
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&saved).unwrap().as_slice(), PAYLOAD);
        assert!(!saw_auth_on_redirect.load(Ordering::SeqCst));

        let creds_err = client
            .download(
                "dev",
                &make_file("00000000000000000000000000000002"),
                &bad_dir,
                None,
                &cancel,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(creds_err.contains("账号"));
        assert_eq!(creds_hits.load(Ordering::SeqCst), 0);

        let foreign_err = client
            .download(
                "dev",
                &make_file("00000000000000000000000000000003"),
                &bad_dir,
                None,
                &cancel,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(foreign_err.contains("HTTPS"));
        assert_eq!(foreign_hits.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read_dir(&bad_dir).unwrap().count(), 0);
    }
}
