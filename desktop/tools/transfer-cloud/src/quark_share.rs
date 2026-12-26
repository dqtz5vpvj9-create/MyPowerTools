//! Quark first-party share-page client (`QuarkShareClient.cs` parity).
//!
//! Strictly separates owner requests (carrying the owner's `Cookie`) from anonymous share/CDN
//! requests (using an isolated visitor cookie jar that never observes owner cookies).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::header::{COOKIE, REFERER, SET_COOKIE, USER_AGENT};
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::http_util::{build_no_redirect_client, read_bytes_bounded, send_bounded};
use crate::models::QuarkShareDescriptor;
use crate::redact::percent_encode_strict;
use crate::validation::is_url_loopback;

pub const DEFAULT_OWNER_ORIGIN: &str = "https://drive-pc.quark.cn/1/clouddrive/";
pub const DEFAULT_SHARE_ORIGIN: &str = "https://drive.quark.cn/1/clouddrive/";
const MAX_API_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct VisitorCookieJar {
    cookies: Mutex<HashMap<String, String>>,
}

impl VisitorCookieJar {
    fn store_from(&self, resp: &Response) {
        let mut guard = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        for raw in resp.headers().get_all(SET_COOKIE).iter() {
            if let Ok(text) = raw.to_str() {
                if let Some(pair) = text.split(';').next() {
                    if let Some((k, v)) = pair.split_once('=') {
                        let k = k.trim();
                        if !k.is_empty() {
                            guard.insert(k.to_string(), v.trim().to_string());
                        }
                    }
                }
            }
        }
    }

    fn header_value(&self) -> Option<String> {
        let guard = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            return None;
        }
        Some(
            guard
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

pub struct QuarkShareClient {
    owner_http: Client,
    anonymous_http: Client,
    visitor_cookies: VisitorCookieJar,
    owner_origin: Url,
    share_origin: Url,
    allow_loopback_download: bool,
}

impl QuarkShareClient {
    pub fn new() -> Result<Self> {
        Self::with_origins(
            Url::parse(DEFAULT_OWNER_ORIGIN)?,
            Url::parse(DEFAULT_SHARE_ORIGIN)?,
            false,
        )
    }

    pub fn with_origins(
        owner_origin: Url,
        share_origin: Url,
        allow_loopback_download: bool,
    ) -> Result<Self> {
        let owner_http = build_no_redirect_client(Duration::from_secs(30), false)?;
        let anonymous_http = build_no_redirect_client(Duration::from_secs(30), false)?;
        Ok(Self {
            owner_http,
            anonymous_http,
            visitor_cookies: VisitorCookieJar::default(),
            owner_origin,
            share_origin,
            allow_loopback_download,
        })
    }

    pub async fn create(
        &self,
        cookie: &str,
        provider_path: &str,
        expires_at: DateTime<Utc>,
        cancel: &CancellationToken,
    ) -> Result<QuarkShareDescriptor> {
        if cookie.trim().is_empty() {
            bail!("请先登录夸克网盘。");
        }
        let now = Utc::now();
        if expires_at <= now || expires_at > now + ChronoDuration::days(7) {
            bail!("附件分享有效期应在未来七天内。");
        }
        let remaining_ms = (expires_at - now)
            .num_milliseconds()
            .clamp(0, 5 * 60 * 1000) as u64;
        let creation_cancel = cancel.child_token();
        let deadline = tokio::time::sleep(Duration::from_millis(remaining_ms));
        tokio::pin!(deadline);

        let parts: Vec<&str> = provider_path
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty()
            || parts
                .iter()
                .any(|p| *p == "." || *p == ".." || p.contains('\\'))
        {
            bail!("网盘文件路径无效。");
        }

        let work = async {
            let mut parent = "0".to_string();
            for name in &parts {
                let mut found = None;
                let mut page = 1u32;
                while found.is_none() {
                    let query = format!(
                        "&pdir_fid={}&_page={page}&_size=100",
                        percent_encode_strict(&parent)
                    );
                    let data = self
                        .api(
                            &self.owner_origin,
                            "file/sort",
                            Method::GET,
                            None,
                            Some(cookie),
                            &query,
                            &creation_cancel,
                        )
                        .await?;
                    let list = data
                        .get("list")
                        .and_then(Value::as_array)
                        .ok_or_else(|| anyhow::anyhow!("夸克网盘目录响应无效。"))?;
                    for entry in list {
                        if entry.get("file_name").and_then(Value::as_str) == Some(*name) {
                            found = entry.get("fid").and_then(Value::as_str).map(String::from);
                            break;
                        }
                    }
                    if list.len() < 100 {
                        break;
                    }
                    page += 1;
                }
                parent = found.ok_or_else(|| anyhow::anyhow!("网盘中尚未找到已上传的附件，请重试。"))?;
            }

            // Quark ignores arbitrary expired_at: type 3 = 7 days.
            let title = *parts.last().unwrap();
            let created = self
                .api(
                    &self.owner_origin,
                    "share",
                    Method::POST,
                    Some(json!({
                        "fid_list": [parent],
                        "title": title,
                        "url_type": 1,
                        "expired_type": 3,
                    })),
                    Some(cookie),
                    "",
                    &creation_cancel,
                )
                .await?;
            let task_id = created
                .get("task_id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("夸克网盘创建分享未返回任务编号。"))?
                .to_string();

            let mut owner_share_id = None;
            let mut attempt = 0u32;
            while owner_share_id.is_none() {
                let query = format!(
                    "&task_id={}&retry_index={attempt}",
                    percent_encode_strict(&task_id)
                );
                let result = self
                    .api(
                        &self.owner_origin,
                        "task",
                        Method::GET,
                        None,
                        Some(cookie),
                        &query,
                        &creation_cancel,
                    )
                    .await?;
                match result.get("status").and_then(Value::as_i64) {
                    Some(2) => {
                        owner_share_id = result
                            .get("share_id")
                            .and_then(Value::as_str)
                            .map(String::from);
                        break;
                    }
                    Some(3) => bail!("夸克网盘创建附件分享失败，请重试。"),
                    _ => {}
                }
                tokio::select! {
                    _ = creation_cancel.cancelled() => bail!("操作已取消。"),
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                attempt += 1;
            }
            let share_id = owner_share_id.unwrap();
            let share = self
                .api(
                    &self.owner_origin,
                    "share/password",
                    Method::POST,
                    Some(json!({ "share_id": share_id })),
                    Some(cookie),
                    "",
                    &creation_cancel,
                )
                .await?;
            let pwd_id = share
                .get("pwd_id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("夸克网盘分享响应缺少 pwd_id。"))?
                .to_string();
            let passcode = share
                .get("passcode")
                .and_then(Value::as_str)
                .map(String::from);
            Ok(QuarkShareDescriptor {
                share_id: pwd_id,
                file_id: parent,
                passcode,
            })
        };

        tokio::select! {
            _ = &mut deadline => {
                creation_cancel.cancel();
                bail!("操作已取消。");
            }
            res = work => res,
        }
    }

    pub async fn open_read(
        &self,
        share: &QuarkShareDescriptor,
        cancel: &CancellationToken,
    ) -> Result<Response> {
        let auth = self
            .api(
                &self.share_origin,
                "share/sharepage/token",
                Method::POST,
                Some(json!({
                    "pwd_id": share.share_id,
                    "passcode": share.passcode.as_deref().unwrap_or(""),
                    "support_visit_limit_private_share": true,
                })),
                None,
                "",
                cancel,
            )
            .await?;
        let stoken = auth
            .get("stoken")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("夸克网盘分享令牌无效。"))?
            .to_string();
        let detail_query = format!(
            "&pwd_id={}&stoken={}&pdir_fid=0&_page=1&_size=100",
            percent_encode_strict(&share.share_id),
            percent_encode_strict(&stoken)
        );
        let listing = self
            .api(
                &self.share_origin,
                "share/sharepage/detail",
                Method::GET,
                None,
                None,
                &detail_query,
                cancel,
            )
            .await?;
        let file_entry = listing
            .get("list")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|f| f.get("fid").and_then(Value::as_str) == Some(share.file_id.as_str()))
            })
            .ok_or_else(|| anyhow::anyhow!("附件分享中已找不到这个文件，请让发送方重新发送。"))?;
        let fid_token = file_entry
            .get("share_fid_token")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("附件分享缺少文件访问令牌。"))?;
        let download_data = self
            .api(
                &self.share_origin,
                "file/share/download",
                Method::POST,
                Some(json!({
                    "fids": [share.file_id],
                    "pwd_id": share.share_id,
                    "stoken": stoken,
                    "fids_token": [fid_token],
                })),
                None,
                "",
                cancel,
            )
            .await?;
        let url_str = download_data
            .get(0)
            .and_then(|entry| entry.get("download_url"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("网盘未返回有效的附件下载入口。"))?;
        let url = Url::parse(url_str)
            .map_err(|_| anyhow::anyhow!("网盘未返回有效的附件下载入口。"))?;
        let allowed = (url.scheme() == "https" && !is_url_loopback(&url))
            || (self.allow_loopback_download && is_url_loopback(&url));
        if !allowed {
            bail!("网盘未返回有效的附件下载入口。");
        }
        let mut req = self
            .anonymous_http
            .get(url)
            .header(REFERER, "https://pan.quark.cn/")
            .header(USER_AGENT, "Mozilla/5.0");
        if let Some(visitor) = self.visitor_cookies.header_value() {
            req = req.header(COOKIE, visitor);
        }
        let resp = send_bounded(req, Duration::from_secs(30), cancel, "网盘分享下载超时。").await?;
        self.visitor_cookies.store_from(&resp);
        if !resp.status().is_success() {
            bail!("网盘分享下载暂不可用（HTTP {}），请重试。", resp.status().as_u16());
        }
        Ok(resp)
    }

    async fn api(
        &self,
        origin: &Url,
        path: &str,
        method: Method,
        body: Option<Value>,
        owner_cookie: Option<&str>,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let full = origin.join(&format!("{path}?pr=ucpro&fr=pc{query}"))?;
        let client = if owner_cookie.is_some() {
            &self.owner_http
        } else {
            &self.anonymous_http
        };
        let mut req = client
            .request(method, full)
            .header(REFERER, "https://pan.quark.cn/")
            .header(USER_AGENT, "Mozilla/5.0");
        if let Some(cookie) = owner_cookie {
            req = req.header(COOKIE, cookie);
        } else if let Some(visitor) = self.visitor_cookies.header_value() {
            req = req.header(COOKIE, visitor);
        }
        if let Some(val) = body {
            req = req.json(&val);
        }
        let resp = send_bounded(req, Duration::from_secs(30), cancel, "夸克网盘分享请求超时。")
            .await?;
        if owner_cookie.is_none() {
            self.visitor_cookies.store_from(&resp);
        }
        if !resp.status().is_success() {
            bail!("夸克网盘分享请求失败（HTTP {}）。", resp.status().as_u16());
        }
        let bytes = read_bytes_bounded(
            resp,
            MAX_API_BYTES,
            Duration::from_secs(30),
            cancel,
            "夸克网盘分享响应过大。",
        )
        .await?;
        let root: Value = serde_json::from_slice(&bytes)?;
        let status = root.get("status").and_then(Value::as_i64).unwrap_or(-1);
        let code = root.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if status != 200 || code != 0 {
            // Never echo provider message bodies that might contain credentials or cookies.
            bail!("夸克网盘分享不可用（code={code}），请检查分享是否过期或被撤销。");
        }
        Ok(root.get("data").cloned().unwrap_or(Value::Null))
    }
}
