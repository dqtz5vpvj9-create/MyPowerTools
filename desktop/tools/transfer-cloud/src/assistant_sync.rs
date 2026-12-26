//! Single reusable synchronization pass for the assistant shared conversation (`AssistantSync.cs` parity).

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::StatusCode;
use tokio_util::sync::CancellationToken;

use crate::models::{
    AssistantIdentity, AssistantItem, AssistantItemKind, AssistantItemState, AssistantManifest,
    AssistantOpenTarget, AssistantReceipt, AssistantState, PROVENANCE_SHARED_RELAY,
    SharedPublishResult,
};
use crate::public_relay::{PublicRelayAuthError, SharedLocatorTransfer};
use crate::stores::AssistantStore;
use crate::validation::validate_item_id;
use crate::webdav::{AssistantListRequest, OpenListClient, RelayUnavailableError};

#[derive(Debug, Clone)]
pub struct AssistantSyncLimits {
    pub publish: usize,
    pub pull: usize,
    pub download: usize,
    pub receipts: usize,
    pub receipt_window_days: i64,
    pub retry_delay_seconds: u64,
}

impl Default for AssistantSyncLimits {
    fn default() -> Self {
        Self {
            publish: 8,
            pull: 50,
            download: 4,
            receipts: 12,
            receipt_window_days: 7,
            retry_delay_seconds: 30,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantMemberProof {
    pub device_id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct AssistantSyncResult {
    pub published: usize,
    pub failed: usize,
    pub received: usize,
    pub downloaded: usize,
    pub receipts_written: usize,
    pub receipts_read: usize,
    pub receipts_checked: usize,
    pub has_more: bool,
    pub message: String,
    pub retry_after: Option<Duration>,
    pub verified: Vec<AssistantMemberProof>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Extension hooks connecting `AssistantSync` to cloud providers, shared locator, cancellation, and UI events.
#[derive(Default)]
pub struct AssistantSyncHooks {
    pub shared_transport: Option<Arc<SharedLocatorTransfer>>,
    pub default_transport_route: Option<String>,
    pub receipt_scan_since: Option<DateTime<Utc>>,
    pub item_token: Option<Arc<dyn Fn(&str) -> CancellationToken + Send + Sync>>,
    pub changed: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    pub publish_filter: Option<Arc<dyn Fn(&AssistantItem) -> bool + Send + Sync>>,
    pub cloud_publisher: Option<
        Arc<
            dyn Fn(
                    AssistantManifest,
                    Option<PathBuf>,
                    CancellationToken,
                ) -> BoxFuture<'static, Result<bool>>
                + Send
                + Sync,
        >,
    >,
    pub cloud_downloader: Option<
        Arc<
            dyn Fn(
                    AssistantManifest,
                    PathBuf,
                    Arc<dyn Fn(i64, i64) + Send + Sync>,
                    CancellationToken,
                ) -> BoxFuture<'static, Result<Option<PathBuf>>>
                + Send
                + Sync,
        >,
    >,
    pub incoming_transport_route: Option<
        Arc<
            dyn Fn(AssistantManifest, CancellationToken) -> BoxFuture<'static, Option<String>>
                + Send
                + Sync,
        >,
    >,
    pub on_file_downloaded: Option<
        Arc<
            dyn Fn(AssistantItem, PathBuf, CancellationToken) -> BoxFuture<'static, Option<String>>
                + Send
                + Sync,
        >,
    >,
}

pub struct AssistantSync {
    store: Arc<AssistantStore>,
    client: OpenListClient,
    limits: AssistantSyncLimits,
    hooks: AssistantSyncHooks,
}

impl AssistantSync {
    pub fn new(
        store: Arc<AssistantStore>,
        client: OpenListClient,
        limits: AssistantSyncLimits,
        hooks: AssistantSyncHooks,
    ) -> Self {
        Self {
            store,
            client,
            limits,
            hooks,
        }
    }

    fn item_scope(&self, item_id: &str, parent: &CancellationToken) -> CancellationToken {
        let linked = parent.child_token();
        if let Some(ref lookup) = self.hooks.item_token {
            let item_tok = lookup(item_id);
            let linked_clone = linked.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = item_tok.cancelled() => linked_clone.cancel(),
                    _ = linked_clone.cancelled() => {}
                }
            });
        }
        linked
    }

    fn notify(&self, progress: bool) {
        if let Some(ref cb) = self.hooks.changed {
            cb(progress);
        }
    }

    fn report_progress(&self, item_id: &str, done: i64) {
        if self.store.report_progress(item_id, done) {
            self.notify(true);
        }
    }

    async fn set_route(&self, item_id: &str, is_text: bool, route: Option<&str>) {
        if is_text {
            return;
        }
        let route_owned = route.map(String::from);
        let id = item_id.to_string();
        let mut changed = false;
        let _ = self
            .store
            .mutate(|state| {
                if let Some(live) = state.find_mut(&id) {
                    if live.transport_route != route_owned {
                        live.transport_route = route_owned;
                        changed = true;
                    }
                }
            })
            .await;
        if changed {
            self.notify(false);
        }
    }

    fn publish_allowed(&self, item: &AssistantItem) -> bool {
        self.hooks
            .publish_filter
            .as_ref()
            .is_none_or(|f| f(item))
    }

    pub async fn sync(
        &self,
        identity: &AssistantIdentity,
        cancel: &CancellationToken,
    ) -> Result<AssistantSyncResult> {
        identity.validate()?;
        let _sync_guard = self.store.sync_gate.lock().await;
        self.sync_core(identity, cancel).await
    }

    async fn sync_core(
        &self,
        identity: &AssistantIdentity,
        cancel: &CancellationToken,
    ) -> Result<AssistantSyncResult> {
        let state = self.store.configure(identity.clone()).await?;
        let mut published = 0usize;
        let mut failed = 0usize;
        let mut received = 0usize;
        let mut downloaded = 0usize;
        let mut written = 0usize;
        let mut read = 0usize;
        let mut checked_receipts = 0usize;
        let mut relay_unhealthy = false;
        let mut shared_requests_remaining = false;
        let mut pull_error: Option<String> = None;
        let mut verified = Vec::new();

        // 1. Publish pending outgoing queue (fewest attempts first to avoid head-of-line starvation).
        let mut queue: Vec<AssistantItem> = state
            .items
            .iter()
            .filter(|i| {
                i.sender_device_id == identity.device_id
                    && i.is_shared_for(&identity.conversation_id)
                    && matches!(i.state, AssistantItemState::Queued | AssistantItemState::Failed)
                    && self.publish_allowed(i)
            })
            .cloned()
            .collect();
        queue.sort_by(|a, b| {
            a.attempts
                .cmp(&b.attempts)
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        for item in queue.into_iter().take(self.limits.publish) {
            if cancel.is_cancelled() {
                bail!("操作已取消。");
            }
            let scope = self.item_scope(&item.id, cancel);
            match self.publish_item(identity, &item, &scope).await {
                Ok(()) => published += 1,
                Err(_) if scope.is_cancelled() && !cancel.is_cancelled() => continue,
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err(err);
                    }
                    failed += 1;
                    if is_relay_failure(&err) {
                        relay_unhealthy = true;
                        break;
                    }
                }
            }
        }

        // 2a. Serve pending shared Tail->Public copy requests.
        if !relay_unhealthy {
            if let Some(ref shared) = self.hooks.shared_transport {
                let latest = self.store.load().await?;
                let mut candidates: Vec<AssistantItem> = latest
                    .items
                    .iter()
                    .filter(|i| {
                        i.sender_device_id == identity.device_id
                            && self.publish_allowed(i)
                            && i.is_shared_for(&identity.conversation_id)
                            && i.shared_storage.as_ref().is_some_and(|s| {
                                s.locator_published && !s.public_stored
                            })
                            && matches!(
                                i.state,
                                AssistantItemState::Stored | AssistantItemState::Delivered
                            )
                    })
                    .cloned()
                    .collect();
                let revision = if candidates.is_empty() {
                    None
                } else {
                    match shared.current_revision(cancel).await {
                        Ok(r) => Some(r),
                        Err(e) if cancel.is_cancelled() => return Err(e),
                        Err(e) => {
                            relay_unhealthy = true;
                            pull_error = Some(format!("读取附件副本请求失败：{e}"));
                            None
                        }
                    }
                };
                if let Some(rev) = revision {
                    candidates.retain(|i| i.shared_request_revision != Some(rev));
                    candidates.sort_by(|a, b| {
                        a.shared_request_checked_at
                            .cmp(&b.shared_request_checked_at)
                            .then_with(|| a.created_at.cmp(&b.created_at))
                    });
                    shared_requests_remaining = candidates.len() > self.limits.publish;
                    for item in candidates.into_iter().take(self.limits.publish) {
                        let scope = self.item_scope(&item.id, cancel);
                        let id = item.id.clone();
                        let _ = self
                            .store
                            .mutate(|s| {
                                if let Some(live) = s.find_mut(&id) {
                                    live.shared_request_checked_at = Some(Utc::now());
                                }
                            })
                            .await;
                        let payload = self.store.payload_path(&item).ok().flatten();
                        let last_route = Arc::new(std::sync::Mutex::new(None::<String>));
                        let last_route_cb = Arc::clone(&last_route);
                        let route_cb = move |r: &str| {
                            *last_route_cb.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(r.to_string());
                        };
                        let serve_res = shared
                            .serve_requests(
                                &item.to_manifest(),
                                &identity.device_id,
                                payload.as_deref(),
                                &route_cb,
                                &scope,
                            )
                            .await;
                        let latest_route = last_route.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(r) = latest_route
                        {
                            self.set_route(&id, item.kind == AssistantItemKind::Text, Some(&r))
                                .await;
                        }
                        match serve_res {
                            Ok(copied) => {
                                if copied {
                                    shared_requests_remaining = true;
                                }
                                let _ = self
                                    .store
                                    .mutate(|s| {
                                        if let Some(live) = s.find_mut(&id) {
                                            live.shared_request_revision = Some(rev);
                                            if copied {
                                                if let Some(ref mut st) = live.shared_storage {
                                                    st.public_stored = true;
                                                }
                                            }
                                        }
                                    })
                                    .await;
                            }
                            Err(_) if scope.is_cancelled() && !cancel.is_cancelled() => {}
                            Err(e) if cancel.is_cancelled() => return Err(e),
                            Err(e) => {
                                relay_unhealthy = true;
                                pull_error = Some(format!("附件副本请求暂未完成：{e}"));
                                break;
                            }
                        }
                    }
                }
            }
        }

        // 2b. Receipt sweep (bounded fair rotation).
        if !relay_unhealthy {
            let now = Utc::now();
            let latest = self.store.load().await?;
            let mut checks: Vec<AssistantItem> = latest
                .items
                .iter()
                .filter(|i| {
                    i.sender_device_id == identity.device_id
                        && i.is_shared_for(&identity.conversation_id)
                        && needs_receipt_check(i, now, self.limits.receipt_window_days)
                        && self.hooks.receipt_scan_since.is_none_or(|since| {
                            i.receipt_checked_at.is_none_or(|t| t < since)
                        })
                })
                .cloned()
                .collect();
            checks.sort_by(|a, b| {
                let pa = if a.target_device_id.is_some() {
                    0
                } else if a.receipts.is_empty() {
                    1
                } else {
                    2
                };
                let pb = if b.target_device_id.is_some() {
                    0
                } else if b.receipts.is_empty() {
                    1
                } else {
                    2
                };
                pa.cmp(&pb)
                    .then_with(|| a.receipt_checked_at.cmp(&b.receipt_checked_at))
                    .then_with(|| a.created_at.cmp(&b.created_at))
            });
            for item in checks.into_iter().take(self.limits.receipts) {
                if cancel.is_cancelled() {
                    bail!("操作已取消。");
                }
                let receipts = match self
                    .client
                    .list_assistant_receipts(&identity.conversation_id, &item.id, cancel)
                    .await
                {
                    Ok(r) => r,
                    Err(e) if cancel.is_cancelled() => return Err(e),
                    Err(e) if is_relay_failure(&e) => {
                        relay_unhealthy = true;
                        break;
                    }
                    Err(e) => return Err(e),
                };
                read += receipts.len();
                checked_receipts += 1;
                for r in &receipts {
                    if !r.device_id.is_empty() && r.device_id != identity.device_id {
                        verified.push(AssistantMemberProof {
                            device_id: r.device_id.clone(),
                            name: r.device_name.clone(),
                        });
                    }
                }
                let stamp = self.hooks.receipt_scan_since.unwrap_or_else(Utc::now);
                let item_id = item.id.clone();
                let mut changed = false;
                let _ = self
                    .store
                    .mutate(|s| {
                        if let Some(live) = s.find_mut(&item_id) {
                            if live.state == AssistantItemState::Cancelled {
                                return;
                            }
                            live.receipt_checked_at = Some(stamp);
                            if !receipts.is_empty() {
                                merge_receipts(live, &receipts);
                                if let Some(ref target) = live.target_device_id {
                                    if live.receipts.iter().any(|r| &r.device_id == target) {
                                        live.state = AssistantItemState::Delivered;
                                    }
                                }
                                changed = true;
                            }
                        }
                    })
                    .await;
                if changed {
                    self.notify(false);
                }
            }
        }

        // 3. Incremental pull of remote manifests.
        let mut page_has_more = false;
        let mut page_invalid_count = 0usize;
        if !relay_unhealthy {
            let latest = self.store.load().await?;
            let req = AssistantListRequest {
                limit: self.limits.pull,
                known_item_ids: latest.known_remote_ids.clone(),
                cursor: None,
            };
            match self
                .client
                .list_assistant(&identity.conversation_id, &req, cancel)
                .await
            {
                Ok(page) => {
                    page_has_more = page.has_more;
                    page_invalid_count = page.invalid_item_ids.len();
                    for m in &page.items {
                        if !m.sender_device_id.is_empty() && m.sender_device_id != identity.device_id
                        {
                            verified.push(AssistantMemberProof {
                                device_id: m.sender_device_id.clone(),
                                name: m.sender_name.clone(),
                            });
                        }
                    }
                    let known_oldest_first: Vec<String> =
                        page.items.iter().rev().map(|m| m.id.clone()).collect();
                    let invalid_ids = page.invalid_item_ids;
                    let discovered: Vec<AssistantItem> = page
                        .items
                        .into_iter()
                        .filter(|m| latest.find(&m.id).is_none())
                        .map(|m| from_manifest(m, &identity.conversation_id))
                        .collect();
                    if !known_oldest_first.is_empty()
                        || !invalid_ids.is_empty()
                        || !discovered.is_empty()
                    {
                        received = discovered.len();
                        self.store
                            .mutate(|s| {
                                s.remember_all(&known_oldest_first);
                                s.remember_all(&invalid_ids);
                                for item in discovered {
                                    if s.find(&item.id).is_none() {
                                        s.items.push(item);
                                    }
                                }
                            })
                            .await?;
                        if received > 0 {
                            self.notify(false);
                        }
                    }
                }
                Err(e) if cancel.is_cancelled() => return Err(e),
                Err(e) if is_relay_failure(&e) => {
                    pull_error = Some(e.to_string());
                    relay_unhealthy = true;
                }
                Err(e) => return Err(e),
            }
        }

        // 4a. Promote incoming text entries locally without network calls.
        let latest = self.store.load().await?;
        let text_ids: Vec<String> = latest
            .items
            .iter()
            .filter(|i| {
                i.sender_device_id != identity.device_id
                    && i.is_shared_for(&identity.conversation_id)
                    && i.kind == AssistantItemKind::Text
                    && i.state == AssistantItemState::Stored
                    && is_addressed_to_me(i, &identity.device_id)
            })
            .map(|i| i.id.clone())
            .collect();
        if !text_ids.is_empty() {
            let mut changed = false;
            self.store
                .mutate(|s| {
                    for id in &text_ids {
                        if let Some(live) = s.find_mut(id) {
                            if live.state == AssistantItemState::Stored {
                                live.state = AssistantItemState::Available;
                                live.error = None;
                                changed = true;
                            }
                        }
                    }
                })
                .await?;
            if changed {
                self.notify(false);
            }
        }

        // 4b. Automatic attachment downloads (<= 15 MiB and not marked manualDownloadOnly).
        if !relay_unhealthy {
            let latest = self.store.load().await?;
            let mut downloads: Vec<AssistantItem> = latest
                .items
                .iter()
                .filter(|i| {
                    i.sender_device_id != identity.device_id
                        && i.is_shared_for(&identity.conversation_id)
                        && i.kind != AssistantItemKind::Text
                        && i.allows_automatic_download()
                        && is_addressed_to_me(i, &identity.device_id)
                        && matches!(
                            i.state,
                            AssistantItemState::Stored | AssistantItemState::Failed
                        )
                })
                .cloned()
                .collect();
            downloads.sort_by(|a, b| {
                a.attempts
                    .cmp(&b.attempts)
                    .then_with(|| a.created_at.cmp(&b.created_at))
                    .then_with(|| a.id.cmp(&b.id))
            });
            for item in downloads.into_iter().take(self.limits.download) {
                if cancel.is_cancelled() {
                    bail!("操作已取消。");
                }
                let scope = self.item_scope(&item.id, cancel);
                match self.download_item(identity, &item, &scope).await {
                    Ok(()) => downloaded += 1,
                    Err(_) if scope.is_cancelled() && !cancel.is_cancelled() => continue,
                    Err(e) => {
                        if cancel.is_cancelled() {
                            return Err(e);
                        }
                        failed += 1;
                        if is_fatal_download_error(&e) {
                            relay_unhealthy = true;
                            break;
                        }
                    }
                }
            }
        }

        // 5. Write receipts only after local content is durable.
        if !relay_unhealthy {
            let latest = self.store.load().await?;
            let mut acks: Vec<AssistantItem> = latest
                .items
                .iter()
                .filter(|i| {
                    i.sender_device_id != identity.device_id
                        && i.is_shared_for(&identity.conversation_id)
                        && i.state == AssistantItemState::Available
                        && i.receipt_at.is_none()
                        && is_addressed_to_me(i, &identity.device_id)
                })
                .cloned()
                .collect();
            acks.sort_by_key(|i| i.created_at);
            for item in acks.into_iter().take(self.limits.receipts) {
                if cancel.is_cancelled() {
                    bail!("操作已取消。");
                }
                let receipt = AssistantReceipt {
                    item_id: item.id.clone(),
                    device_id: identity.device_id.clone(),
                    device_name: identity.name.clone(),
                    saved_at: Utc::now(),
                    bytes: if item.kind == AssistantItemKind::Text {
                        0
                    } else {
                        item.size
                    },
                };
                match self
                    .client
                    .write_assistant_receipt(&identity.conversation_id, &receipt, cancel)
                    .await
                {
                    Ok(_) => {
                        let id = item.id.clone();
                        let saved_at = receipt.saved_at;
                        let _ = self
                            .store
                            .mutate(|s| {
                                if let Some(live) = s.find_mut(&id) {
                                    if live.state == AssistantItemState::Available {
                                        live.receipt_at = Some(saved_at);
                                        live.error = None;
                                    }
                                }
                            })
                            .await;
                        written += 1;
                        self.notify(false);
                    }
                    Err(e) if cancel.is_cancelled() => return Err(e),
                    Err(e) if is_relay_failure(&e) => {
                        let id = item.id.clone();
                        let reason = format!("回执写入失败：{e}");
                        let _ = self
                            .store
                            .mutate(|s| {
                                if let Some(live) = s.find_mut(&id) {
                                    if live.state == AssistantItemState::Available
                                        && live.receipt_at.is_none()
                                    {
                                        live.error = Some(reason);
                                    }
                                }
                            })
                            .await;
                        relay_unhealthy = true;
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        let after = self.store.load().await?;
        let progressed = published > 0
            || received > 0
            || downloaded > 0
            || written > 0
            || checked_receipts > 0
            || page_invalid_count > 0;
        let pending = after.items.iter().any(|i| {
            (i.sender_device_id == identity.device_id
                && i.is_shared_for(&identity.conversation_id)
                && i.state == AssistantItemState::Queued
                && self.publish_allowed(i))
                || (i.sender_device_id != identity.device_id
                    && i.is_shared_for(&identity.conversation_id)
                    && i.kind != AssistantItemKind::Text
                    && i.allows_automatic_download()
                    && is_addressed_to_me(i, &identity.device_id)
                    && i.state == AssistantItemState::Stored)
        });
        let receipt_checks_remaining = self.hooks.receipt_scan_since.is_some_and(|since| {
            let now = Utc::now();
            after.items.iter().any(|i| {
                i.sender_device_id == identity.device_id
                    && i.is_shared_for(&identity.conversation_id)
                    && needs_receipt_check(i, now, self.limits.receipt_window_days)
                    && i.receipt_checked_at.is_none_or(|t| t < since)
            })
        });
        let has_more = !relay_unhealthy
            && (shared_requests_remaining
                || receipt_checks_remaining
                || (progressed && (page_has_more || pending)));
        let mut message = format!(
            "发布 {published} 条，失败 {failed} 条，接收 {received} 条，下载 {downloaded} 个，回执 {written} 份。"
        );
        if let Some(err) = pull_error {
            message.push_str(&format!(" 拉取失败：{err}"));
        }
        Ok(AssistantSyncResult {
            published,
            failed,
            received,
            downloaded,
            receipts_written: written,
            receipts_read: read,
            receipts_checked: checked_receipts,
            has_more,
            message,
            retry_after: if relay_unhealthy {
                Some(Duration::from_secs(self.limits.retry_delay_seconds))
            } else {
                None
            },
            verified,
        })
    }

    pub async fn ensure_local(
        &self,
        identity: &AssistantIdentity,
        item_id: &str,
        cancel: &CancellationToken,
    ) -> Result<AssistantOpenTarget> {
        identity.validate()?;
        validate_item_id(item_id)?;
        let scope = self.item_scope(item_id, cancel);
        let _sync_guard = self.store.sync_gate.lock().await;
        let state = self.store.configure(identity.clone()).await?;
        let item = state
            .find(item_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("会话中没有这条记录：{item_id}。"))?;
        if item.has_local_content() {
            return Ok(item.open_target());
        }
        if !item.is_shared_for(&identity.conversation_id) {
            bail!("这条记录不属于当前共享会话，无法从该会话下载。请重新连接原设备或会话。");
        }
        if item.kind == AssistantItemKind::Text {
            let id = item_id.to_string();
            let updated = self
                .store
                .mutate(|s| {
                    if let Some(live) = s.find_mut(&id) {
                        if live.state != AssistantItemState::Cancelled {
                            live.state = AssistantItemState::Available;
                            live.error = None;
                        }
                    }
                })
                .await?;
            return Ok(updated
                .find(item_id)
                .map(AssistantItem::open_target)
                .unwrap_or_else(|| item.open_target()));
        }
        if item.sender_device_id == identity.device_id {
            bail!("本机待发副本不存在，无法打开，请重新发送。");
        }
        let id = item_id.to_string();
        let mut claimed = false;
        self.store
            .mutate(|s| {
                if let Some(live) = s.find_mut(&id) {
                    if live.state != AssistantItemState::Cancelled {
                        live.state = AssistantItemState::Downloading;
                        live.error = None;
                        claimed = true;
                    }
                }
            })
            .await?;
        if !claimed {
            bail!("条目已取消。");
        }
        match self.download_payload(identity, &item, &scope).await {
            Ok(path) => {
                let mut retained = None;
                let updated = self
                    .store
                    .mutate(|s| {
                        if let Some(live) = s.find_mut(&id) {
                            if live.state == AssistantItemState::Downloading {
                                live.local_path = Some(path.to_string_lossy().to_string());
                                live.state = AssistantItemState::Available;
                                live.bytes_done = live.size;
                                live.error = None;
                            }
                            retained = live.local_path.clone();
                        }
                    })
                    .await?;
                if retained.as_deref() != Some(path.to_string_lossy().as_ref()) && path.exists() {
                    let _ = tokio::fs::remove_file(&path).await;
                }
                Ok(updated
                    .find(item_id)
                    .map(AssistantItem::open_target)
                    .unwrap_or_else(|| item.open_target()))
            }
            Err(e) if scope.is_cancelled() => {
                self.restore_item(&id, AssistantItemState::Stored).await;
                Err(e)
            }
            Err(e) => {
                let current = self.store.load().await?;
                let has_local = current.find(item_id).is_some_and(AssistantItem::has_local_content);
                if !has_local {
                    self.fail_item(&id, &e.to_string()).await;
                    return Err(e);
                }
                Ok(current.find(item_id).unwrap().open_target())
            }
        }
    }

    async fn publish_item(
        &self,
        identity: &AssistantIdentity,
        item: &AssistantItem,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let payload = self.store.payload_path(item)?;
        if item.kind != AssistantItemKind::Text {
            let Some(ref p) = payload else {
                self.fail_item(&item.id, "待发副本不存在，无法发送。").await;
                bail!("待发副本不存在，无法发送。");
            };
            if !p.exists() {
                self.fail_item(&item.id, "待发副本不存在，无法发送。").await;
                bail!("待发副本不存在，无法发送。");
            }
        }
        let id = item.id.clone();
        let mut claimed = false;
        self.store
            .mutate(|s| {
                if let Some(live) = s.find_mut(&id) {
                    if matches!(
                        live.state,
                        AssistantItemState::Queued | AssistantItemState::Failed
                    ) {
                        live.state = AssistantItemState::Sending;
                        live.error = None;
                        live.bytes_done = 0;
                        claimed = true;
                    }
                }
            })
            .await?;
        if !claimed {
            bail!("条目已取消或已处理。");
        }
        self.notify(false);

        let manifest = item.to_manifest();
        let mut placement: Option<SharedPublishResult> = None;
        let pub_res: Result<()> = async {
            if let Some(ref cloud_pub) = self.hooks.cloud_publisher {
                if cloud_pub(manifest.clone(), payload.clone(), cancel.clone()).await? {
                    return Ok(());
                }
            }
            if let Some(ref shared) = self.hooks.shared_transport {
                let is_text = item.kind == AssistantItemKind::Text;
                let progress_store = Arc::clone(&self.store);
                let progress_cb = self.hooks.changed.clone();
                let pid = item.id.clone();
                let progress: Arc<dyn Fn(i64, i64) + Send + Sync> = Arc::new(move |done, _| {
                    if progress_store.report_progress(&pid, done) {
                        if let Some(ref cb) = progress_cb {
                            cb(true);
                        }
                    }
                });
                let last_route = Arc::new(std::sync::Mutex::new(None::<String>));
                let last_route_cb = Arc::clone(&last_route);
                let route_cb = move |r: &str| {
                    *last_route_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.to_string());
                };
                let pub_res = shared
                    .publish(
                        &manifest,
                        payload.as_deref(),
                        Some(progress),
                        &route_cb,
                        cancel,
                    )
                    .await;
                let latest_route = last_route.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(r) = latest_route {
                    self.set_route(&id, is_text, Some(&r)).await;
                }
                placement = Some(pub_res?);
                return Ok(());
            }
            self.set_route(
                &item.id,
                item.kind == AssistantItemKind::Text,
                self.hooks.default_transport_route.as_deref(),
            )
            .await;
            let progress_store = Arc::clone(&self.store);
            let progress_cb = self.hooks.changed.clone();
            let pid = item.id.clone();
            let progress: Arc<dyn Fn(i64, i64) + Send + Sync> = Arc::new(move |done, _| {
                if progress_store.report_progress(&pid, done) {
                    if let Some(ref cb) = progress_cb {
                        cb(true);
                    }
                }
            });
            self.client
                .publish_assistant(
                    &identity.conversation_id,
                    &manifest,
                    payload.as_deref(),
                    Some(progress),
                    cancel,
                )
                .await?;
            Ok(())
        }
        .await;

        match pub_res {
            Ok(()) => {
                let mut stored = false;
                self.store
                    .mutate(|s| {
                        if let Some(live) = s.find_mut(&id) {
                            if live.state == AssistantItemState::Sending {
                                live.state = AssistantItemState::Stored;
                                live.bytes_done = live.size;
                                live.error = None;
                                live.shared_storage = placement.clone();
                                stored = true;
                            }
                        }
                    })
                    .await?;
                if stored {
                    self.notify(false);
                    Ok(())
                } else {
                    bail!("条目已取消。")
                }
            }
            Err(e) if cancel.is_cancelled() => {
                self.restore_item(&id, AssistantItemState::Queued).await;
                Err(e)
            }
            Err(e) => {
                self.fail_item(&id, &e.to_string()).await;
                Err(e)
            }
        }
    }

    async fn download_item(
        &self,
        identity: &AssistantIdentity,
        item: &AssistantItem,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if item.has_local_content() {
            let id = item.id.clone();
            self.store
                .mutate(|s| {
                    if let Some(live) = s.find_mut(&id) {
                        if live.state != AssistantItemState::Cancelled {
                            live.state = AssistantItemState::Available;
                            live.error = None;
                        }
                    }
                })
                .await?;
            self.notify(false);
            return Ok(());
        }
        if item.state == AssistantItemState::Cancelled {
            bail!("条目已取消。");
        }
        let id = item.id.clone();
        let mut claimed = false;
        self.store
            .mutate(|s| {
                if let Some(live) = s.find_mut(&id) {
                    if matches!(
                        live.state,
                        AssistantItemState::Stored | AssistantItemState::Failed
                    ) {
                        live.state = AssistantItemState::Downloading;
                        live.error = None;
                        claimed = true;
                    }
                }
            })
            .await?;
        if !claimed {
            bail!("条目已取消或已处理。");
        }
        self.notify(false);

        match self.download_payload(identity, item, cancel).await {
            Ok(saved_path) => {
                let mut final_loc = saved_path.to_string_lossy().to_string();
                if let Some(ref on_dl) = self.hooks.on_file_downloaded {
                    if let Some(exported) = on_dl(item.clone(), saved_path.clone(), cancel.clone()).await {
                        if !exported.is_empty() {
                            final_loc = exported;
                        }
                    }
                }
                let mut received = false;
                self.store
                    .mutate(|s| {
                        if let Some(live) = s.find_mut(&id) {
                            if live.state == AssistantItemState::Downloading {
                                live.local_path = Some(final_loc.clone());
                                live.state = AssistantItemState::Available;
                                live.bytes_done = live.size;
                                live.error = None;
                                received = true;
                            }
                        }
                    })
                    .await?;
                if received {
                    self.notify(false);
                    Ok(())
                } else {
                    bail!("条目已取消。")
                }
            }
            Err(e) if cancel.is_cancelled() => {
                self.restore_item(&id, AssistantItemState::Stored).await;
                Err(e)
            }
            Err(e) => {
                self.fail_item(&id, &e.to_string()).await;
                Err(e)
            }
        }
    }

    async fn download_payload(
        &self,
        identity: &AssistantIdentity,
        item: &AssistantItem,
        cancel: &CancellationToken,
    ) -> Result<PathBuf> {
        let dir = self.store.inbox_directory(item)?;
        let manifest = item.to_manifest();
        let progress_store = Arc::clone(&self.store);
        let progress_cb = self.hooks.changed.clone();
        let pid = item.id.clone();
        let progress: Arc<dyn Fn(i64, i64) + Send + Sync> = Arc::new(move |done, _| {
            if progress_store.report_progress(&pid, done) {
                if let Some(ref cb) = progress_cb {
                    cb(true);
                }
            }
        });
        if let Some(ref cloud_dl) = self.hooks.cloud_downloader {
            if let Some(path) = cloud_dl(
                manifest.clone(),
                dir.clone(),
                Arc::clone(&progress),
                cancel.clone(),
            )
            .await?
            {
                self.set_route(&item.id, false, Some("cloud-quark")).await;
                return Ok(path);
            }
        }
        if let Some(ref shared) = self.hooks.shared_transport {
            if let Some(locator) = shared.locate(&item.id, cancel).await? {
                if !manifest.same_message(&locator.message) {
                    bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
                }
                let existing = item.local_path.as_deref().map(Path::new);
                let progress_ref = |d: i64, t: i64| progress(d, t);
                let last_route = Arc::new(std::sync::Mutex::new(None::<String>));
                let last_route_cb = Arc::clone(&last_route);
                let route_cb = move |r: &str| {
                    *last_route_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.to_string());
                };
                let res = shared
                    .fetch(
                        &locator,
                        &identity.device_id,
                        &dir,
                        existing,
                        Some(&progress_ref),
                        &route_cb,
                        cancel,
                    )
                    .await;
                let latest_route = last_route.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(r) = latest_route {
                    self.set_route(&item.id, false, Some(&r)).await;
                }
                let res = res?;
                if res.waiting_for_public_copy {
                    bail!("{}", res.error.unwrap_or_else(|| "等待公网副本。".to_string()));
                }
                return res
                    .path
                    .ok_or_else(|| anyhow::anyhow!("未能获取共享附件。"));
            }
        }
        let route = match self.hooks.incoming_transport_route {
            Some(ref resolver) => resolver(manifest.clone(), cancel.clone()).await,
            None => self.hooks.default_transport_route.clone(),
        };
        self.set_route(&item.id, false, route.as_deref()).await;
        let progress_ref = |d: i64, t: i64| progress(d, t);
        self.client
            .download_assistant(
                &identity.conversation_id,
                &manifest,
                &dir,
                Some(&progress_ref),
                cancel,
            )
            .await
    }

    async fn fail_item(&self, item_id: &str, message: &str) {
        let id = item_id.to_string();
        let msg = message.to_string();
        let mut changed = false;
        let _ = self
            .store
            .mutate(|s| {
                if let Some(live) = s.find_mut(&id) {
                    if !matches!(
                        live.state,
                        AssistantItemState::Cancelled
                            | AssistantItemState::Delivered
                            | AssistantItemState::Available
                    ) {
                        live.state = AssistantItemState::Failed;
                        live.error = Some(msg);
                        live.attempts += 1;
                        changed = true;
                    }
                }
            })
            .await;
        if changed {
            self.notify(false);
        }
    }

    async fn restore_item(&self, item_id: &str, target: AssistantItemState) {
        let id = item_id.to_string();
        let _ = self
            .store
            .mutate(|s| {
                if let Some(live) = s.find_mut(&id) {
                    if matches!(
                        live.state,
                        AssistantItemState::Sending | AssistantItemState::Downloading
                    ) {
                        live.state = target;
                        live.bytes_done = 0;
                    }
                }
            })
            .await;
    }
}

fn needs_receipt_check(item: &AssistantItem, now: DateTime<Utc>, window_days: i64) -> bool {
    if item.state != AssistantItemState::Stored {
        return false;
    }
    if let Some(ref target) = item.target_device_id {
        return !item.receipts.iter().any(|r| &r.device_id == target);
    }
    item.receipts.is_empty() || item.created_at >= now - ChronoDuration::days(window_days)
}

fn is_addressed_to_me(item: &AssistantItem, device_id: &str) -> bool {
    item.target_device_id.is_none() || item.target_device_id.as_deref() == Some(device_id)
}

fn is_relay_failure(err: &anyhow::Error) -> bool {
    err.is::<RelayUnavailableError>()
        || err.is::<PublicRelayAuthError>()
        || err.is::<reqwest::Error>()
        || err.is::<std::io::Error>()
        || err.is::<serde_json::Error>()
        || {
            let msg = err.to_string();
            msg.contains("HTTP ")
                || msg.contains("超时")
                || msg.contains("连接")
                || msg.contains("XML")
                || msg.contains("中转")
                || msg.contains("OpenList")
        }
}

fn is_fatal_download_error(err: &anyhow::Error) -> bool {
    if err.is::<PublicRelayAuthError>() || err.is::<reqwest::Error>() {
        return true;
    }
    if let Some(ru) = err.downcast_ref::<RelayUnavailableError>() {
        return matches!(
            ru.status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
        );
    }
    false
}

fn from_manifest(manifest: AssistantManifest, conversation_id: &str) -> AssistantItem {
    AssistantItem {
        id: manifest.id,
        kind: manifest.kind,
        text: manifest.text,
        name: manifest.name,
        size: manifest.size,
        created_at: manifest.created_at,
        sender_device_id: manifest.sender_device_id,
        sender_name: manifest.sender_name,
        target_device_id: manifest.target_device_id,
        conversation_id: Some(conversation_id.to_string()),
        provenance: Some(PROVENANCE_SHARED_RELAY.to_string()),
        source_relay: None,
        deposit_routes: Vec::new(),
        shared_storage: None,
        shared_request_checked_at: None,
        shared_request_revision: None,
        state: AssistantItemState::Stored,
        transport_route: None,
        bytes_done: 0,
        local_path: None,
        manual_download_only: false,
        error: None,
        receipts: Vec::new(),
        attempts: 0,
        receipt_at: None,
        receipt_checked_at: None,
    }
}

fn merge_receipts(item: &mut AssistantItem, receipts: &[AssistantReceipt]) {
    let mut map: HashMap<String, AssistantReceipt> = HashMap::new();
    for r in &item.receipts {
        map.insert(r.device_id.clone(), r.clone());
    }
    for r in receipts {
        let replace = map
            .get(&r.device_id)
            .is_none_or(|prev| r.saved_at > prev.saved_at);
        if replace {
            map.insert(r.device_id.clone(), r.clone());
        }
    }
    let mut merged: Vec<AssistantReceipt> = map.into_values().collect();
    merged.sort_by_key(|r| r.saved_at);
    item.receipts = merged;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Mutex;

    use super::*;
    use crate::redact::new_id_hex_32;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = new_id_hex_32().unwrap();
            let path = std::env::temp_dir().join(format!("mpt-c05-{label}-{}", &id[..12]));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn live_sync_preserves_sending_until_commit() {
        let dir = TempDir::new("live-sending");
        let assistant_dir = dir.0.join("assistant");
        let state_gate = Arc::new(Mutex::new(()));
        let sync_gate = Arc::new(Mutex::new(()));
        let store = Arc::new(
            AssistantStore::new(assistant_dir.clone()).with_shared_gates(
                Arc::clone(&state_gate),
                Arc::clone(&sync_gate),
                true,
            ),
        );
        // Mirror a sibling crate store sharing the same gates after its own startup load.
        let sibling = Arc::new(
            AssistantStore::new(assistant_dir.clone()).with_shared_gates(
                Arc::clone(&state_gate),
                Arc::clone(&sync_gate),
                true,
            ),
        );
        let identity = AssistantIdentity {
            device_id: "pc-local".to_string(),
            name: "Local PC".to_string(),
            conversation_id: "self-b3e8cc6d".to_string(),
        };
        store.configure(identity.clone()).await.unwrap();
        sibling.load().await.unwrap();

        let payload_path = dir.0.join("note.bin");
        std::fs::write(&payload_path, b"hello-bytes").unwrap();
        let created = store
            .enqueue(
                &identity,
                Some("hello"),
                &[payload_path.to_string_lossy().to_string()],
                None,
            )
            .await
            .unwrap();
        let text_item = created[0].clone();
        let file_item = created[1].clone();
        let text_id = text_item.id.clone();
        let file_id = file_item.id.clone();

        let publish_calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&publish_calls);
        let store_hook = Arc::clone(&store);
        let sibling_hook = Arc::clone(&sibling);
        let assistant_dir_hook = assistant_dir.clone();
        let cancel_target = Arc::new(std::sync::Mutex::new(None::<String>));
        let cancel_target_hook = Arc::clone(&cancel_target);
        let cancelled_mid_flight = Arc::new(std::sync::Mutex::new(None::<String>));
        let cancelled_mid_flight_hook = Arc::clone(&cancelled_mid_flight);

        let hooks = AssistantSyncHooks {
            cloud_publisher: Some(Arc::new(move |manifest, _payload, _ct| {
                let calls = Arc::clone(&calls_hook);
                let store = Arc::clone(&store_hook);
                let sibling = Arc::clone(&sibling_hook);
                let assistant_dir = assistant_dir_hook.clone();
                let cancel_target = Arc::clone(&cancel_target_hook);
                let cancelled_id = Arc::clone(&cancelled_mid_flight_hook);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let id = manifest.id.clone();

                    // Live reload, cache invalidation, and sibling mutate must keep Sending intact.
                    let loaded = store.load().await?;
                    assert_eq!(
                        loaded.find(&id).unwrap().state,
                        AssistantItemState::Sending
                    );
                    store.invalidate_cache();
                    let reloaded = store.load().await?;
                    assert_eq!(
                        reloaded.find(&id).unwrap().state,
                        AssistantItemState::Sending
                    );
                    store
                        .mutate(|s| {
                            let live = s.find_mut(&id).unwrap();
                            assert_eq!(live.state, AssistantItemState::Sending);
                            live.receipt_checked_at = Some(Utc::now());
                            if live.kind != AssistantItemKind::Text {
                                live.transport_route = Some("public-relay".to_string());
                            }
                        })
                        .await?;
                    let is_cancel_target =
                        cancel_target.lock().unwrap().as_deref() == Some(id.as_str());
                    if !is_cancel_target {
                        sibling
                            .mutate(|s| {
                                let live = s.find_mut(&id).unwrap();
                                assert_eq!(live.state, AssistantItemState::Sending);
                                live.receipts.push(AssistantReceipt {
                                    item_id: id.clone(),
                                    device_id: "peer-direct".to_string(),
                                    device_name: "Peer".to_string(),
                                    saved_at: Utc::now(),
                                    bytes: live.size,
                                });
                            })
                            .await?;
                    }

                    let disk_json: serde_json::Value = serde_json::from_str(
                        &std::fs::read_to_string(assistant_dir.join("assistant.json"))?,
                    )?;
                    let disk_state = disk_json["items"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|v| v["id"] == id)
                        .unwrap()["state"]
                        .as_str()
                        .unwrap();
                    assert_eq!(disk_state, "sending");

                    // Simulate concurrent user cancel winning over an in-flight PUT 201.
                    if is_cancel_target {
                        *cancelled_id.lock().unwrap() = Some(id.clone());
                        store
                            .mutate(|s| {
                                assert!(s.try_cancel(&id));
                            })
                            .await?;
                    }
                    Ok(true)
                })
            })),
            ..Default::default()
        };

        // Dummy loopback URL never dialed because cloud_publisher handles the publish.
        let client = OpenListClient::new("http://127.0.0.1:1/dav/", "u", "p").unwrap();
        let sync = AssistantSync::new(
            Arc::clone(&store),
            client,
            AssistantSyncLimits::default(),
            hooks,
        );

        let cancel = CancellationToken::new();
        sync.publish_item(&identity, &text_item, &cancel)
            .await
            .unwrap();
        let after_text = store.load().await.unwrap();
        let committed_text = after_text.find(&text_id).unwrap();
        assert_eq!(committed_text.state, AssistantItemState::Stored);
        assert_eq!(committed_text.bytes_done, committed_text.size);
        assert!(committed_text.error.is_none());
        assert_eq!(committed_text.receipts.len(), 1);
        assert_eq!(publish_calls.load(Ordering::SeqCst), 1);

        // Attempting to publish an already Stored item must refuse without double publication.
        assert!(
            sync.publish_item(&identity, committed_text, &cancel)
                .await
                .is_err()
        );
        assert_eq!(publish_calls.load(Ordering::SeqCst), 1);

        // File item also commits Stored with its route preserved.
        sync.publish_item(&identity, &file_item, &cancel)
            .await
            .unwrap();
        let after_file = store.load().await.unwrap();
        let committed_file = after_file.find(&file_id).unwrap();
        assert_eq!(committed_file.state, AssistantItemState::Stored);
        assert_eq!(
            committed_file.transport_route.as_deref(),
            Some("public-relay")
        );
        assert_eq!(publish_calls.load(Ordering::SeqCst), 2);

        // Cancellation landing before commit must never be overwritten back to Stored or Queued.
        let cancel_item = store
            .enqueue(&identity, Some("cancel-me"), &[], None)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let cancel_id = cancel_item.id.clone();
        *cancel_target.lock().unwrap() = Some(cancel_id.clone());
        assert!(
            sync.publish_item(&identity, &cancel_item, &cancel)
                .await
                .is_err()
        );
        assert_eq!(
            cancelled_mid_flight.lock().unwrap().as_deref(),
            Some(cancel_id.as_str())
        );
        let after_cancel = store.load().await.unwrap();
        let cancelled = after_cancel.find(&cancel_id).unwrap();
        assert_eq!(cancelled.state, AssistantItemState::Cancelled);
        assert!(cancelled.error.is_none());

        // Startup recovery on a brand-new store still demotes in-flight states and persists them.
        store
            .mutate(|s| {
                s.find_mut(&text_id).unwrap().state = AssistantItemState::Sending;
                s.find_mut(&file_id).unwrap().state = AssistantItemState::Downloading;
            })
            .await
            .unwrap();
        let restarted = Arc::new(
            AssistantStore::new(assistant_dir).with_shared_gates(
                Arc::new(Mutex::new(())),
                Arc::new(Mutex::new(())),
                true,
            ),
        );
        let recovered = restarted.load().await.unwrap();
        assert_eq!(
            recovered.find(&text_id).unwrap().state,
            AssistantItemState::Queued
        );
        assert_eq!(
            recovered.find(&file_id).unwrap().state,
            AssistantItemState::Stored
        );
        // Subsequent bypass_cache reload must still see Queued/Stored (recovery persisted to disk).
        let post_recovery = restarted.mutate(|_| {}).await.unwrap();
        assert_eq!(
            post_recovery.find(&text_id).unwrap().state,
            AssistantItemState::Queued
        );
        assert_eq!(
            post_recovery.find(&file_id).unwrap().state,
            AssistantItemState::Stored
        );
    }

    #[tokio::test]
    async fn publish_commit_survives_unswept_sibling_and_windows_reader_lock() {
        let dir = TempDir::new("publish-win-lock");
        let assistant_dir = dir.0.join("assistant");
        let state_gate = Arc::new(Mutex::new(()));
        let sync_gate = Arc::new(Mutex::new(()));
        let store = Arc::new(
            AssistantStore::new(assistant_dir.clone()).with_shared_gates(
                Arc::clone(&state_gate),
                Arc::clone(&sync_gate),
                true,
            ),
        );
        // Deliberately leave `sibling` unloaded until `store` is mid-flight in Sending.
        let sibling = Arc::new(
            AssistantStore::new(assistant_dir.clone()).with_shared_gates(
                Arc::clone(&state_gate),
                Arc::clone(&sync_gate),
                true,
            ),
        );
        let identity = AssistantIdentity {
            device_id: "pc-local".to_string(),
            name: "Local PC".to_string(),
            conversation_id: "self-b3e8cc6d".to_string(),
        };
        store.configure(identity.clone()).await.unwrap();
        let created = store
            .enqueue(&identity, Some("hello shared relay"), &[], None)
            .await
            .unwrap();
        let item = created[0].clone();
        let item_id = item.id.clone();

        let publish_calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&publish_calls);
        let sibling_hook = Arc::clone(&sibling);
        let assistant_dir_hook = assistant_dir.clone();
        let reader_handle: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let reader_hook = Arc::clone(&reader_handle);

        let hooks = AssistantSyncHooks {
            cloud_publisher: Some(Arc::new(move |manifest, _payload, _ct| {
                let calls = Arc::clone(&calls_hook);
                let sibling = Arc::clone(&sibling_hook);
                let assistant_dir = assistant_dir_hook.clone();
                let reader_slot = Arc::clone(&reader_hook);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let id = manifest.id.clone();

                    // Un-swept sibling sharing state_gate must NOT demote live Sending back to Queued.
                    let sibling_state = sibling.load().await?;
                    assert_eq!(
                        sibling_state.find(&id).unwrap().state,
                        AssistantItemState::Sending
                    );
                    sibling
                        .mutate(|s| {
                            let live = s.find_mut(&id).unwrap();
                            assert_eq!(live.state, AssistantItemState::Sending);
                            live.receipt_checked_at = Some(Utc::now());
                        })
                        .await?;

                    let state_path = assistant_dir.join("assistant.json");
                    let disk_json: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&state_path)?)?;
                    let disk_state = disk_json["items"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|v| v["id"] == id)
                        .unwrap()["state"]
                        .as_str()
                        .unwrap();
                    assert_eq!(disk_state, "sending");

                    // Hold a FILE_SHARE_READ-only handle across the Sending -> Stored rename on Windows.
                    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                    let handle = std::thread::spawn(move || {
                        let file = {
                            #[cfg(windows)]
                            {
                                use std::os::windows::fs::OpenOptionsExt;
                                const FILE_SHARE_READ: u32 = 0x0000_0001;
                                std::fs::OpenOptions::new()
                                    .read(true)
                                    .share_mode(FILE_SHARE_READ)
                                    .open(&state_path)
                                    .unwrap()
                            }
                            #[cfg(not(windows))]
                            {
                                std::fs::File::open(&state_path).unwrap()
                            }
                        };
                        ready_tx.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(20));
                        drop(file);
                    });
                    ready_rx.await.unwrap();
                    *reader_slot.lock().unwrap() = Some(handle);
                    Ok(true)
                })
            })),
            ..Default::default()
        };

        let client = OpenListClient::new("http://127.0.0.1:1/dav/", "u", "p").unwrap();
        let sync = AssistantSync::new(
            Arc::clone(&store),
            client,
            AssistantSyncLimits::default(),
            hooks,
        );
        let cancel = CancellationToken::new();
        sync.publish_item(&identity, &item, &cancel).await.unwrap();

        let join = reader_handle.lock().unwrap().take().unwrap();
        join.join().unwrap();

        assert_eq!(publish_calls.load(Ordering::SeqCst), 1);
        for candidate in [store.load().await.unwrap(), sibling.load().await.unwrap()] {
            let committed = candidate.find(&item_id).unwrap();
            assert_eq!(committed.state, AssistantItemState::Stored);
            assert_eq!(committed.attempts, 0);
            assert!(committed.error.is_none());
            assert!(committed.receipt_checked_at.is_some());
        }
        let disk_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(assistant_dir.join("assistant.json")).unwrap())
                .unwrap();
        let disk_item = disk_json["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == item_id)
            .unwrap();
        assert_eq!(disk_item["state"], "stored");
        assert_eq!(disk_item["attempts"], 0);
        assert!(disk_item["error"].is_null());
        assert!(
            !std::fs::read_dir(&assistant_dir)
                .unwrap()
                .any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".tmp"))
        );

        // Fresh state_gate (simulated restart) still recovers stuck Sending back to Queued.
        store
            .mutate(|s| {
                s.find_mut(&item_id).unwrap().state = AssistantItemState::Sending;
            })
            .await
            .unwrap();
        let restarted = AssistantStore::new(assistant_dir).with_shared_gates(
            Arc::new(Mutex::new(())),
            Arc::new(Mutex::new(())),
            true,
        );
        let recovered = restarted.load().await.unwrap();
        assert_eq!(
            recovered.find(&item_id).unwrap().state,
            AssistantItemState::Queued
        );
    }
}
