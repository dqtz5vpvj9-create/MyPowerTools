//! Embedded local OpenList storage provider administration client
//! (`OpenListCloudAccountClient.cs` parity). Never returns raw error bodies containing credentials.

use std::time::Duration;

use anyhow::{Result, bail};
use reqwest::header::AUTHORIZATION;
use reqwest::{Client, Response};
use serde_json::{Value, json};
use tokio::io::AsyncRead;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::http_util::{
    build_no_redirect_client, read_bytes_bounded, send_bounded, send_streaming_request,
};
use crate::models::CloudFolder;
use crate::redact::{new_id_hex_32, percent_encode_strict};
use crate::validation::{is_url_loopback, url_authority, validate_mount_path};

const MAX_API_BYTES: usize = 4 * 1024 * 1024;

pub fn provider_addition(provider: &str, credential: &str) -> Result<Value> {
    match provider {
        "quark" => Ok(json!({
            "cookie": credential,
            "root_folder_id": "0",
            "order_by": "none",
            "order_direction": "asc",
        })),
        "baidu" => Ok(json!({
            "refresh_token": credential,
            "root_folder_path": "/",
            "use_online_api": true,
            "api_url_address": "https://api.oplist.org/baiduyun/renewapi",
            "download_api": "official",
            "custom_crack_ua": "netdisk",
            "upload_thread": "3",
            "upload_api": "https://d.pcs.baidu.com",
            "use_dynamic_upload_api": true,
        })),
        _ => bail!("不支持该网盘。"),
    }
}

pub struct OpenListCloudAccountClient {
    http: Client,
    origin: Url,
    password: String,
    token: Option<String>,
    control_timeout: Duration,
}

impl OpenListCloudAccountClient {
    pub fn new(origin: Url, password: String) -> Result<Self> {
        Self::with_timeout(origin, password, Duration::from_secs(120))
    }

    pub fn with_timeout(origin: Url, password: String, control_timeout: Duration) -> Result<Self> {
        if !is_url_loopback(&origin) {
            bail!("账号管理只允许本机嵌入服务。");
        }
        let http = build_no_redirect_client(Duration::from_secs(30), true)?;
        Ok(Self {
            http,
            origin,
            password,
            token: None,
            control_timeout,
        })
    }

    pub async fn login(&mut self, cancel: &CancellationToken) -> Result<()> {
        let auth = self
            .api(
                "/api/auth/login",
                Some(json!({
                    "username": "admin",
                    "password": self.password,
                })),
                cancel,
            )
            .await?;
        let token = auth
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("本机网盘服务登录响应无效。"))?;
        self.token = Some(token.to_string());
        Ok(())
    }

    pub async fn mount(
        &self,
        provider: &str,
        credential: &str,
        mount_path: &str,
        cancel: &CancellationToken,
    ) -> Result<i32> {
        let addition = serde_json::to_string(&provider_addition(provider, credential)?)?;
        let driver = if provider == "quark" {
            "Quark"
        } else {
            "BaiduNetdisk"
        };
        let data = self
            .api(
                "/api/admin/storage/create",
                Some(json!({
                    "mount_path": mount_path,
                    "driver": driver,
                    "addition": addition,
                    "order": 0,
                    "cache_expiration": 30,
                    "web_proxy": true,
                    "webdav_policy": "native_proxy",
                    "disabled": false,
                })),
                cancel,
            )
            .await?;
        data.get("id")
            .and_then(Value::as_i64)
            .map(|id| id as i32)
            .ok_or_else(|| anyhow::anyhow!("挂载存储未返回编号。"))
    }

    pub async fn unmount(&self, storage_id: i32, cancel: &CancellationToken) -> Result<()> {
        self.api(
            &format!("/api/admin/storage/delete?id={storage_id}"),
            None,
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn set_paused(
        &self,
        storage_id: i32,
        paused: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let action = if paused { "disable" } else { "enable" };
        self.api(
            &format!("/api/admin/storage/{action}?id={storage_id}"),
            None,
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn folders(
        &self,
        mount: &str,
        parent: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<CloudFolder>> {
        validate_mount_path(mount, parent)?;
        let data = self
            .api(
                "/api/fs/list",
                Some(json!({
                    "path": parent,
                    "password": "",
                    "page": 1,
                    "per_page": 0,
                    "refresh": true,
                })),
                cancel,
            )
            .await?;
        let Some(content) = data.get("content").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        let mut folders = Vec::new();
        for entry in content {
            if entry.get("is_dir").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let Some(name) = entry.get("name").and_then(Value::as_str) else {
                continue;
            };
            folders.push(CloudFolder {
                id: format!("{}/{}", parent.trim_end_matches('/'), name),
                name: name.to_string(),
                parent_id: Some(parent.to_string()),
            });
        }
        Ok(folders)
    }

    pub async fn prepare(&self, mount: &str, folder: &str, cancel: &CancellationToken) -> Result<()> {
        validate_mount_path(mount, folder)?;
        let slash = folder
            .rfind('/')
            .ok_or_else(|| anyhow::anyhow!("目录路径无效。"))?;
        let parent = &folder[..slash];
        let existing = self.folders(mount, parent, cancel).await?;
        if !existing.iter().any(|f| f.id == folder) {
            self.api("/api/fs/mkdir", Some(json!({ "path": folder })), cancel)
                .await?;
        }
        // Probe only an unguessable new object owned by this operation; never delete user files.
        let check_name = format!(".mpt-check-{}", new_id_hex_32()?);
        let check_path = format!("{folder}/{check_name}");
        let probe_bytes = format!("MPT read/write check {}", new_id_hex_32()?).into_bytes();
        let probe_len = probe_bytes.len() as i64;
        self.upload(
            mount,
            &check_path,
            std::io::Cursor::new(probe_bytes.clone()),
            probe_len,
            cancel,
        )
        .await?;
        let read_res: Result<()> = async {
            let resp = self.open_read(mount, &check_path, cancel).await?;
            let actual = read_bytes_bounded(
                resp,
                probe_bytes.len() + 1024,
                self.control_timeout,
                cancel,
                "网盘目录读写确认失败，请重试。",
            )
            .await?;
            if actual != probe_bytes {
                bail!("网盘目录读写确认失败，请重试。");
            }
            Ok(())
        }
        .await;
        let cleanup_cancel = CancellationToken::new();
        let _ = self
            .api(
                "/api/fs/remove",
                Some(json!({ "dir": folder, "names": [check_name] })),
                &cleanup_cancel,
            )
            .await;
        read_res
    }

    pub async fn upload<R: AsyncRead + Unpin + Send + 'static>(
        &self,
        mount: &str,
        path: &str,
        content: R,
        length: i64,
        cancel: &CancellationToken,
    ) -> Result<()> {
        validate_mount_path(mount, path)?;
        let url = self.origin.join("/api/fs/put")?;
        let mut builder = self
            .http
            .put(url)
            .header("File-Path", percent_encode_strict(path))
            .header("As-Task", "false")
            .header("Overwrite", "false");
        if let Some(ref tok) = self.token {
            builder = builder.header(AUTHORIZATION, tok);
        }
        let resp = send_streaming_request(
            builder,
            content,
            Some(length),
            Duration::from_secs(60),
            None,
            cancel,
        )
        .await?;
        if !resp.status().is_success() {
            bail!(
                "网盘目录无法写入（HTTP {}），请检查登录与空间。",
                resp.status().as_u16()
            );
        }
        let bytes = read_bytes_bounded(
            resp,
            MAX_API_BYTES,
            self.control_timeout,
            cancel,
            "网盘上传响应过大。",
        )
        .await?;
        let body: Value = serde_json::from_slice(&bytes)?;
        if body.get("code").and_then(Value::as_i64) != Some(200) {
            bail!("网盘上传失败，请检查账号权限与剩余空间。");
        }
        Ok(())
    }

    pub async fn open_read(
        &self,
        mount: &str,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Response> {
        validate_mount_path(mount, path)?;
        let info = self
            .api(
                "/api/fs/get",
                Some(json!({ "path": path, "password": "" })),
                cancel,
            )
            .await?;
        let raw_str = info
            .get("raw_url")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("网盘没有返回本机代理读取入口，请重试。"))?;
        let raw_url = self.origin.join(raw_str)?;
        // Never forward admin token to an external provider/CDN.
        if !url_authority(&raw_url).eq_ignore_ascii_case(&url_authority(&self.origin))
            || !raw_url.path().starts_with("/p/")
        {
            bail!("网盘没有返回本机代理读取入口，请重试。");
        }
        let resp = send_bounded(
            self.http.get(raw_url),
            self.control_timeout,
            cancel,
            "网盘读取超时，请重试。",
        )
        .await?;
        if !resp.status().is_success() {
            bail!("网盘读取失败（HTTP {}）。", resp.status().as_u16());
        }
        Ok(resp)
    }

    async fn api(
        &self,
        path: &str,
        body: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let url = self.origin.join(path)?;
        let mut builder = self.http.post(url);
        if let Some(ref tok) = self.token {
            builder = builder.header(AUTHORIZATION, tok);
        }
        if let Some(val) = body {
            builder = builder.json(&val);
        }
        let resp = send_bounded(
            builder,
            self.control_timeout,
            cancel,
            "本机网盘服务请求超时，请重试。",
        )
        .await?;
        if !resp.status().is_success() {
            bail!("本机网盘服务请求失败，请重试。");
        }
        let bytes = read_bytes_bounded(
            resp,
            MAX_API_BYTES,
            self.control_timeout,
            cancel,
            "本机网盘服务响应过大。",
        )
        .await?;
        let json: Value = serde_json::from_slice(&bytes)?;
        let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if code != 200 {
            if path == "/api/admin/storage/create" {
                if let Some(created_id) = json
                    .get("data")
                    .and_then(|d| d.get("id"))
                    .and_then(Value::as_i64)
                    .filter(|id| *id > 0)
                {
                    let cleanup = CancellationToken::new();
                    let _ = Box::pin(self.unmount(created_id as i32, &cleanup)).await;
                }
            }
            let message = json.get("message").and_then(Value::as_str).unwrap_or("");
            let lower = message.to_ascii_lowercase();
            let category = if lower.contains("login") || message.contains("登录") {
                "登录已失效"
            } else if lower.contains("space") || message.contains("空间") {
                "空间或配额限制"
            } else if lower.contains("forbidden") || lower.contains("permission") {
                "权限不足"
            } else {
                "提供方操作失败"
            };
            let clean_path = path.split('?').next().unwrap_or(path);
            bail!("{category}（{clean_path}，code={code}），请重新登录并检查空间。");
        }
        Ok(json.get("data").cloned().unwrap_or(Value::Null))
    }
}
