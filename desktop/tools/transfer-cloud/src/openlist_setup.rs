//! Managed OpenList dedicated WebDAV account setup (`OpenListSetup.cs` parity).
//!
//! Only an account whose saved identity matches the remote record exactly is reused or updated;
//! accounts are never claimed by `mpt-` prefix or list position.

use std::time::Duration;

use anyhow::{Result, bail};
use reqwest::header::AUTHORIZATION;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::http_util::{build_no_redirect_client, read_bytes_bounded, send_bounded};
use crate::models::RelayAccount;
use crate::redact::{new_managed_username, percent_decode_strict};
use crate::validation::{url_authority, validate_webdav_parsed_url};

pub const MANAGED_PREFIX: &str = "mpt-";
/// Upload/create-directory plus WebDAV read/write; no admin, delete, move, or rename rights.
pub const RELAY_ACCOUNT_PERMISSION: i32 = (1 << 3) | (1 << 8) | (1 << 9);
const MAX_API_JSON_BYTES: usize = 2 * 1024 * 1024;

pub fn match_saved_account<'a>(
    users: &'a [RelayAccount],
    existing: Option<&RelayAccount>,
) -> Option<&'a RelayAccount> {
    let saved = existing?;
    if saved.username.is_empty() {
        return None;
    }
    if let Some(exact) = users
        .iter()
        .find(|u| u.id == saved.id && u.username == saved.username)
    {
        return Some(exact);
    }
    // Exact saved username still recovers after server-side renumbering.
    users.iter().find(|u| u.username == saved.username)
}

pub fn extract_base_path(directory: &Url) -> Result<String> {
    let abs = directory.path();
    if !abs.starts_with("/dav/") || abs.trim_end_matches('/') == "/dav" {
        bail!("请先在网盘管理中挂载网盘，再填写这台 OpenList 上的 /dav/网盘/互传目录。");
    }
    let decoded = percent_decode_strict(&abs[4..])?;
    let trimmed = decoded.trim_matches('/');
    if trimmed.is_empty()
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        bail!("互传目录请填写已挂载网盘中的具体文件夹。");
    }
    Ok(trimmed.to_string())
}

pub async fn connect_relay_account(
    server: &Url,
    admin_password: &str,
    directory: &Url,
    relay_password: &str,
    existing: Option<&RelayAccount>,
    cancel: &CancellationToken,
) -> Result<RelayAccount> {
    validate_webdav_parsed_url(server)?;
    validate_webdav_parsed_url(directory)?;
    if !url_authority(server).eq_ignore_ascii_case(&url_authority(directory)) {
        bail!(
            "请填写本机 OpenList 的目录地址：{}/dav/网盘/互传目录。",
            url_authority(server)
        );
    }
    let base_path = extract_base_path(directory)?;
    let http = build_no_redirect_client(Duration::from_secs(30), true)?;
    let timeout = Duration::from_secs(30);

    let login_url = server.join("/api/auth/login")?;
    let login_resp = send_bounded(
        http.post(login_url).json(&json!({
            "username": "admin",
            "password": admin_password,
        })),
        timeout,
        cancel,
        "OpenList 登录超时。",
    )
    .await?;
    let auth = read_api_data(login_resp, timeout, cancel).await?;
    let token = auth
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("OpenList 登录响应缺少令牌。"))?
        .to_string();

    let users = list_users(&http, server, &token, timeout, cancel).await?;
    let matched = match_saved_account(&users, existing);
    let username = match matched {
        Some(acc) => acc.username.clone(),
        None => new_managed_username()?,
    };
    let mut id = 0;
    if let Some(acc) = matched {
        let update_url = server.join("/api/admin/user/update")?;
        let resp = send_bounded(
            http.post(update_url)
                .header(AUTHORIZATION, &token)
                .json(&json!({
                    "id": acc.id,
                    "username": acc.username,
                    "password": relay_password,
                    "base_path": base_path,
                    "role": 0,
                    "permission": RELAY_ACCOUNT_PERMISSION,
                    "disabled": false,
                })),
            timeout,
            cancel,
            "OpenList 更新账号超时。",
        )
        .await?;
        read_api_data(resp, timeout, cancel).await?;
        id = acc.id;
    } else {
        let create_url = server.join("/api/admin/user/create")?;
        let resp = send_bounded(
            http.post(create_url)
                .header(AUTHORIZATION, &token)
                .json(&json!({
                    "username": username,
                    "password": relay_password,
                    "base_path": base_path,
                    "role": 0,
                    "permission": RELAY_ACCOUNT_PERMISSION,
                    "disabled": false,
                })),
            timeout,
            cancel,
            "OpenList 创建账号超时。",
        )
        .await?;
        let created = read_api_data(resp, timeout, cancel).await?;
        if let Some(created_id) = created.get("id").and_then(Value::as_i64) {
            id = created_id as i32;
        }
    }

    if id <= 0 {
        let refreshed = list_users(&http, server, &token, timeout, cancel).await?;
        id = refreshed
            .into_iter()
            .find(|u| u.username == username)
            .map(|u| u.id)
            .unwrap_or(0);
    }
    if id <= 0 {
        bail!("已配置 OpenList 专用账号，但未能确认账号编号，请重试。");
    }
    Ok(RelayAccount { id, username })
}

async fn list_users(
    http: &reqwest::Client,
    server: &Url,
    token: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<RelayAccount>> {
    let url = server.join("/api/admin/user/list?page=1&per_page=0")?;
    let resp = send_bounded(
        http.get(url).header(AUTHORIZATION, token),
        timeout,
        cancel,
        "读取 OpenList 账号列表超时。",
    )
    .await?;
    let data = read_api_data(resp, timeout, cancel).await?;
    let Some(content) = data.get("content").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut users = Vec::new();
    for entry in content {
        let name = entry.get("username").and_then(Value::as_str);
        let id = entry.get("id").and_then(Value::as_i64).unwrap_or(0) as i32;
        if let Some(username) = name {
            if id > 0 && !username.is_empty() {
                users.push(RelayAccount {
                    id,
                    username: username.to_string(),
                });
            }
        }
    }
    Ok(users)
}

async fn read_api_data(
    resp: reqwest::Response,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Value> {
    if !resp.status().is_success() {
        bail!("OpenList 返回 HTTP {}。", resp.status().as_u16());
    }
    let bytes = read_bytes_bounded(
        resp,
        MAX_API_JSON_BYTES,
        timeout,
        cancel,
        "OpenList 响应超过大小上限。",
    )
    .await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 200 {
        let msg = body.get("message").and_then(Value::as_str).unwrap_or("");
        bail!("OpenList 配置失败：{msg}");
    }
    Ok(body.get("data").cloned().unwrap_or(Value::Null))
}
