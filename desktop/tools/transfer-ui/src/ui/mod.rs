//! Native Chinese CPUI 0.4.3 file-transfer workspace page.
//!
//! Renders no outer global navigation or page title; the host shell mounts
//! [`Page::show`] directly inside its content area and executes any emitted
//! `(command, args)` tuple asynchronously.

mod advanced;
mod chat;
mod cloud;
mod sheets;
mod sidebar;

use std::collections::BTreeSet;
use std::path::PathBuf;

use cpui::{Color, FileDialog, FileDialogOutcome, IconName, Rect, Side, Ui};
use serde_json::{Value, json};

use crate::commands;
use crate::model::{AppState, AssistantItem, format_size};
use crate::qr;

pub(crate) const WIDE_BREAKPOINT: f32 = 640.0;
pub(crate) const SIDEBAR_WIDTH: f32 = 264.0;
pub(crate) const FILE_DIALOG_ATTACH_FILES: &str = "mpt-ft-attach-files";
pub(crate) const FILE_DIALOG_ATTACH_IMAGES: &str = "mpt-ft-attach-images";
pub(crate) const FILE_DIALOG_RECEIVE_DIR: &str = "mpt-ft-receive-dir";
pub(crate) const FILE_DIALOG_DROP_FILE: &str = "mpt-ft-drop-file";
pub(crate) const FILE_DIALOG_ADVANCED_FILES: &str = "mpt-ft-advanced-files";
pub(crate) const SHEET_ID: &str = "mpt-ft-sheet";
const REFRESH_ASSISTANT: u8 = 1;
const REFRESH_LEGACY: u8 = 2;
const REFRESH_CLOUD: u8 = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DirectoryTab {
    #[default]
    Chats,
    Contacts,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SheetKind {
    #[default]
    None,
    Setup,
    Pair,
    Link,
    PublicRoom,
    DeviceCard,
    ConversationDetails,
    DevicePicker,
    ForwardConfirm,
    Receive,
    Diagnostics,
    Storage,
    WebDrop,
    CloudAccounts,
    ItemDetail,
    OpenedText,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CloudSubPage {
    #[default]
    Home,
    Providers,
    AuthIntro,
    Authorization,
    Manage,
    Pause,
    Disconnect,
    Policy,
    DefaultAccount,
    Folders,
    Cleanup,
    Privacy,
    Help,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LegacyRoute {
    #[default]
    Direct,
    Relay,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FormState {
    // Composer / conversation
    pub search_query: String,
    pub composer_text: String,
    pub attachments: Vec<String>,
    pub draft_dirty: bool,
    pub notice_dismissed: bool,
    pub remember_requests: BTreeSet<String>,
    // Pair / link sheets
    pub pair_code_input: String,
    pub link_code_input: String,
    // Storage cleanup selection
    pub storage_selected: BTreeSet<String>,
    // WebDrop creation
    pub drop_file_path: String,
    pub drop_ttl_text: String,
    pub drop_max_downloads_text: String,
    // Cloud accounts sub-flow
    pub cloud_page: CloudSubPage,
    pub cloud_provider_id: String,
    pub cloud_account_id: String,
    pub cloud_policy_mode: String,
    pub cloud_default_choice: String,
    pub cloud_folder_parent_id: String,
    // Advanced classic transfer & OpenList
    pub adv_files: Vec<String>,
    pub adv_peer_id: String,
    pub adv_route: LegacyRoute,
    pub adv_pair_input: String,
    pub adv_cloud_code_input: String,
    pub adv_receive_dir: String,
    pub adv_device_id: String,
    pub adv_listen_ip: String,
    pub adv_max_gib_text: String,
    pub adv_webdav_url: String,
    pub adv_webdav_user: String,
    pub adv_webdav_pass: String,
    pub adv_settings_seeded: bool,
    pub adv_batch_counter: u64,
    // Pending selection targets
    pub contact_device_id: String,
    pub forward_item: Option<AssistantItem>,
    pub detail_item: Option<AssistantItem>,
    pub opened_text_title: String,
    pub opened_text_body: String,
    pub confirm_remove_peer: bool,
}

/// Host-driven CPUI page for MyPowerTools file transfer.
#[derive(Default)]
pub struct Page {
    pub(crate) state: AppState,
    last_snapshot: Value,
    initial_inspect_sent: bool,
    active_conversation_key: String,
    active_target_device_id: Option<String>,
    active_target_name: String,
    directory_tab: DirectoryTab,
    narrow_chat_open: bool,
    advanced_mode: bool,
    sheet: SheetKind,
    pending_open_sheet: bool,
    sheet_feedback: String,
    sheet_feedback_warning: bool,
    forms: FormState,
    pending_cmd: Option<(String, Value)>,
    last_event_seq: u64,
    pending_refresh: u8,
    after_apply_pending: bool,
    receiving_prefers_legacy: bool,
}

impl Page {
    /// Creates a new page with no mock data and empty form state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Renders one frame of the file-transfer UI and optionally emits one
    /// `(command_id, args)` tuple for the host to execute.
    ///
    /// On the first call with an empty `{}` snapshot, emits a single safe
    /// read-only `file-transfer.assistant.inspect` query. Never emits writes
    /// automatically.
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &Value,
    ) -> Option<(String, Value)> {
        // 1. Ingest snapshot data without re-applying on `_event`- or `_busy`-only updates.
        let (prev_busy, next_busy) = (
            self.state.meta.busy,
            snapshot.get("_busy").and_then(Value::as_bool).unwrap_or(false),
        );
        let mut applied_cmd = None;
        if !values_eq_except_meta(snapshot, &self.last_snapshot) {
            let prev_notice = self.state.last_notice.clone();
            let prev_err = self.state.last_notice_is_error;
            let prev_cmd = snapshot
                .get("_command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            self.last_snapshot = snapshot.clone();
            self.state.apply_snapshot(snapshot);
            if self.state.last_notice != prev_notice || self.state.last_notice_is_error != prev_err {
                self.forms.notice_dismissed = false;
                if self.sheet != SheetKind::None && self.state.last_notice_is_error {
                    self.sheet_feedback = self.state.last_notice.clone();
                    self.sheet_feedback_warning = true;
                }
            }
            self.after_apply_pending = next_busy;
            if !next_busy {
                self.after_snapshot_applied(&prev_cmd);
            }
            self.pending_refresh &= !satisfied_mask(&prev_cmd);
            applied_cmd = Some(prev_cmd);
        } else if prev_busy != next_busy {
            self.state.meta.busy = next_busy;
            if !next_busy && std::mem::take(&mut self.after_apply_pending) {
                let cmd = self.state.meta.command.clone();
                self.after_snapshot_applied(&cmd);
            }
        }

        // 2. Ensure default active conversation resolves to current shared key.
        if self.active_conversation_key.is_empty() {
            if !self.state.saved_active_conversation.is_empty() {
                self.select_conversation(
                    self.state.saved_active_conversation.clone(),
                    self.state
                        .saved_active_conversation
                        .strip_prefix(commands::DEVICE_KEY_PREFIX)
                        .map(str::to_owned),
                    None,
                );
            } else {
                self.active_conversation_key =
                    self.state.assistant.shared_conversation_key().to_owned();
                self.active_target_device_id = None;
                self.active_target_name = "文件传输助手".to_owned();
            }
        } else if self.active_target_device_id.is_none()
            && (self.active_conversation_key == commands::SHARED_CONVERSATION_FALLBACK)
            && !self.state.assistant.identity.conversation_key.is_empty()
        {
            self.active_conversation_key = self.state.assistant.identity.conversation_key.clone();
        }

        // 3. Emit a single safe initial inspect when host starts with `{}`.
        if !self.initial_inspect_sent
            && !self.state.meta.busy
            && !self.state.assistant.loaded
            && self.state.meta.command.is_empty()
            && self.state.meta.error.is_empty()
        {
            self.initial_inspect_sent = true;
            self.emit(commands::ASSISTANT_INSPECT, json!({}));
        }

        // 4. Consume coalesced `_event` updates, file dialog results, and window-level file drops.
        self.consume_event(snapshot, applied_cmd.as_deref());
        self.poll_file_dialogs(ui);
        self.handle_dropped_files(ui);

        // 5. Render workspace without outer global title/navigation chrome.
        let (win_w, _) = ui.window_size();
        let wide = win_w >= WIDE_BREAKPOINT;

        if self.advanced_mode {
            advanced::show(self, ui);
        } else if wide {
            ui.row().fill().items_stretch().children(|ui| {
                ui.column()
                    .w(SIDEBAR_WIDTH)
                    .h_fill()
                    .bg_surface()
                    .children(|ui| {
                        sidebar::show(self, ui, false);
                    });
                ui.vertical_separator();
                ui.column().fill().children(|ui| {
                    chat::show(self, ui, false);
                });
            });
        } else if self.narrow_chat_open {
            chat::show(self, ui, true);
        } else {
            sidebar::show(self, ui, true);
        }

        // 6. Render active modal sheet (if any).
        if std::mem::take(&mut self.pending_open_sheet) && self.sheet != SheetKind::None {
            ui.open_dialog(SHEET_ID);
        }
        sheets::show(self, ui);

        // 7. Emit at most one deferred event refresh when idle and no command won this frame.
        if let Some((cmd, _)) = self.pending_cmd.as_ref() {
            self.pending_refresh &= !satisfied_mask(cmd);
        } else if !self.state.meta.busy && self.pending_refresh != 0 {
            let (bit, cmd) = if self.pending_refresh & REFRESH_ASSISTANT != 0 {
                (REFRESH_ASSISTANT, commands::ASSISTANT_INSPECT)
            } else if self.pending_refresh & REFRESH_CLOUD != 0 {
                (REFRESH_CLOUD, commands::CLOUD_ACCOUNTS_INSPECT)
            } else {
                (REFRESH_LEGACY, commands::INSPECT)
            };
            self.pending_refresh &= !bit;
            self.emit(cmd, json!({}));
        }
        self.pending_cmd.take()
    }

    fn consume_event(&mut self, snapshot: &Value, applied_cmd: Option<&str>) {
        let Some(ev) = snapshot.get("_event").filter(|v| v.is_object()) else { return };
        let Some(seq) = event_u64(ev, "seq").filter(|&s| s > self.last_event_seq) else { return };
        self.last_event_seq = seq;
        let payload = ev.get("payload").unwrap_or(&Value::Null);
        let active = if self.advanced_mode { REFRESH_LEGACY } else { REFRESH_ASSISTANT };
        let refresh = match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "transfer.changed" => {
                let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
                if state.is_empty() || state == "unknown" {
                    0
                } else {
                    let total = event_u64(payload, "total").unwrap_or(0);
                    let raw = event_u64(payload, "done").unwrap_or(0);
                    let done = if total > 0 { raw.min(total) } else { raw };
                    self.state.legacy.progress_state = state.to_owned();
                    self.state.legacy.progress_done = done.min(i64::MAX as u64) as i64;
                    self.state.legacy.progress_total = total.min(i64::MAX as u64) as i64;
                    let term = matches!(state, "completed" | "received" | "failed" | "cancelled");
                    if term { active } else { 0 }
                }
            }
            "transfer.idle"
                if matches!(
                    self.state.legacy.progress_state.as_str(),
                    "started" | "pending" | "sending" | "uploading" | "downloading"
                ) =>
            {
                self.state.legacy.progress_state = "idle".to_owned();
                active
            }
            "transfer.events.lagged" => active,
            "file-transfer.assistant.changed" => match payload.get("reason").and_then(Value::as_str) {
                Some("open" | "other") | None => 0,
                Some(_) => REFRESH_ASSISTANT,
            },
            "file-transfer.cloud.accounts.changed"
                if (self.sheet == SheetKind::CloudAccounts || self.state.cloud.loaded)
                    && matches!(
                        payload.get("reason").and_then(Value::as_str),
                        Some("authorization" | "cancelled" | "accounts" | "preparing")
                    ) => REFRESH_CLOUD,
            _ => 0,
        };
        if refresh != 0 && satisfied_mask(applied_cmd.unwrap_or("")) & refresh == 0 {
            self.pending_refresh |= refresh;
        }
    }

    pub(crate) fn emit(&mut self, command: &str, args: Value) {
        if self.pending_cmd.is_none() {
            self.pending_cmd = Some(commands::cmd(command, args));
        }
    }

    pub(crate) fn set_notice(&mut self, text: impl Into<String>, is_error: bool) {
        self.state.last_notice = text.into();
        self.state.last_notice_is_error = is_error;
        self.forms.notice_dismissed = false;
    }

    pub(crate) fn set_sheet_feedback(&mut self, text: impl Into<String>, warning: bool) {
        self.sheet_feedback = text.into();
        self.sheet_feedback_warning = warning;
    }

    pub(crate) fn clear_sheet_feedback(&mut self) {
        self.sheet_feedback.clear();
        self.sheet_feedback_warning = false;
    }

    pub(crate) fn open_sheet(&mut self, ui: &mut Ui<'_>, sheet: SheetKind) {
        self.sheet = sheet;
        self.clear_sheet_feedback();
        if sheet != SheetKind::Pair {
            self.forms.pair_code_input.clear();
        }
        if sheet != SheetKind::Link {
            self.forms.link_code_input.clear();
        }
        if sheet == SheetKind::WebDrop && self.forms.drop_ttl_text.is_empty() {
            self.forms.drop_ttl_text = "1800".to_owned();
            self.forms.drop_max_downloads_text = "0".to_owned();
        }
        if sheet == SheetKind::CloudAccounts {
            self.forms.cloud_page = CloudSubPage::Home;
        }
        if sheet == SheetKind::DeviceCard {
            self.forms.confirm_remove_peer = false;
        }
        ui.open_dialog(SHEET_ID);
    }

    pub(crate) fn close_sheet(&mut self, ui: &mut Ui<'_>) {
        self.sheet = SheetKind::None;
        self.clear_sheet_feedback();
        // Scrub credential/code inputs whenever a sheet closes.
        self.forms.pair_code_input.clear();
        self.forms.link_code_input.clear();
        self.forms.forward_item = None;
        self.forms.confirm_remove_peer = false;
        self.state.legacy.last_pair_code = None;
        self.state.legacy.last_link_code = None;
        self.state.legacy.last_pair_preview = None;
        self.state.legacy.last_link_preview = None;
        ui.close_dialog(SHEET_ID);
    }

    pub(crate) fn select_conversation(
        &mut self,
        key: String,
        device_id: Option<String>,
        name: Option<String>,
    ) {
        // Stash current draft in local map before switching.
        if !self.active_conversation_key.is_empty() {
            let entry = self
                .state
                .drafts
                .entry(self.active_conversation_key.clone())
                .or_default();
            entry.draft_text = self.forms.composer_text.clone();
            entry.attachment_paths = self.forms.attachments.clone();
            entry.target_device_id = self.active_target_device_id.clone();
            entry.target_name = self.active_target_name.clone();
        }

        self.active_conversation_key = key.clone();
        self.active_target_device_id = device_id.clone();
        self.active_target_name = name.unwrap_or_else(|| {
            if let Some(id) = device_id.as_deref() {
                self.state
                    .remembered_devices()
                    .into_iter()
                    .find(|d| d.device_id == id)
                    .map(|d| d.name)
                    .unwrap_or_else(|| id.to_owned())
            } else if key == "history" {
                "历史记录".to_owned()
            } else {
                "文件传输助手".to_owned()
            }
        });

        if let Some(saved) = self.state.drafts.get(&key) {
            self.forms.composer_text = saved.draft_text.clone();
            self.forms.attachments = saved.attachment_paths.clone();
        } else {
            self.forms.composer_text.clear();
            self.forms.attachments.clear();
        }
        self.forms.draft_dirty = false;
        self.narrow_chat_open = true;
    }

    pub(crate) fn is_receiving(&self) -> bool {
        if self.receiving_prefers_legacy {
            self.state.legacy.receiving
        } else if self.state.assistant.loaded {
            self.state.assistant.receiving
        } else {
            self.state.legacy.receiving
        }
    }

    pub(crate) fn is_tailnet_listener_running(&self) -> bool {
        if self.receiving_prefers_legacy {
            self.state.legacy.tailnet_listener
        } else if self.state.assistant.loaded {
            self.state.assistant.tailnet_listener
        } else {
            self.state.legacy.tailnet_listener
        }
    }

    pub(crate) fn receive_directory_text(&self) -> &str {
        let form = self.forms.adv_receive_dir.trim();
        if !form.is_empty() {
            form
        } else {
            self.state.legacy.receive_directory.trim()
        }
    }

    pub(crate) fn target_requires_pairing(&self) -> bool {
        self.active_target_device_id.as_deref().is_some_and(|id| {
            self.state
                .remembered_devices()
                .into_iter()
                .find(|d| d.device_id == id)
                .is_some_and(|d| d.requires_pairing || !d.can_private_message)
        })
    }

    pub(crate) fn has_delivery_target(&self) -> bool {
        if self.active_target_device_id.is_some() {
            return !self.target_requires_pairing();
        }
        let identity = &self.state.assistant.identity;
        (identity.public_state() == "public" && identity.authorization_error.is_empty())
            || identity.linked
    }

    pub(crate) fn build_receive_settings_args(&self) -> Result<Value, &'static str> {
        let mut args = serde_json::Map::new();
        let device_id = self.forms.adv_device_id.trim();
        if !device_id.is_empty() {
            args.insert("deviceId".to_owned(), json!(device_id));
        }
        let receive_dir = self.forms.adv_receive_dir.trim();
        if !receive_dir.is_empty() {
            args.insert("receiveDirectory".to_owned(), json!(receive_dir));
        }
        args.insert(
            "listenAddress".to_owned(),
            json!(self.forms.adv_listen_ip.trim()),
        );
        let max_gib = self.forms.adv_max_gib_text.trim();
        if !max_gib.is_empty() {
            match max_gib.parse::<i64>() {
                Ok(gib) if (1..=1024).contains(&gib) => {
                    args.insert("maxReceiveGiB".to_owned(), json!(gib));
                }
                _ => return Err("接收上限请填写 1 到 1024 之间的整数。"),
            }
        }
        Ok(Value::Object(args))
    }

    fn attachment_notice(&self, verb: &str, added: usize, noun: &str) -> String {
        if self.active_target_device_id.is_some() {
            if self.target_requires_pairing() {
                format!("已{verb} {added} {noun}；发送给该设备前需先完成配对。")
            } else {
                format!("已{verb} {added} {noun}，点发送。")
            }
        } else if !self.has_delivery_target() {
            format!("已{verb} {added} {noun}；未连接设备前仅暂存本机，送达对方需先添加设备。")
        } else {
            format!("已{verb} {added} {noun}，点发送。")
        }
    }

    fn after_snapshot_applied(&mut self, cmd: &str) {
        let is_legacy_inspect = cmd == commands::INSPECT
            || (cmd.is_empty()
                && self.state.meta.error.is_empty()
                && self.last_snapshot.get("settings").is_some()
                && self.last_snapshot.get("peers").is_some());
        let is_assistant_inspect = matches!(cmd, commands::ASSISTANT_INSPECT | commands::ASSISTANT_SYNC)
            || (cmd.is_empty()
                && self.state.meta.error.is_empty()
                && self.last_snapshot.get("identity").is_some()
                && self.last_snapshot.get("items").is_some());
        if is_legacy_inspect {
            self.receiving_prefers_legacy = true;
        } else if is_assistant_inspect {
            self.receiving_prefers_legacy = false;
        }
        if self.sheet == SheetKind::Receive
            && matches!(
                cmd,
                commands::CONFIGURE | commands::RECEIVE_START | commands::RECEIVE_STOP
            )
            && !self.state.last_notice_is_error
            && !self.state.last_notice.is_empty()
        {
            self.set_sheet_feedback(self.state.last_notice.clone(), false);
        }
        if cmd == commands::ASSISTANT_SEND && !self.state.last_notice_is_error {
            self.forms.composer_text.clear();
            self.forms.attachments.clear();
            self.forms.draft_dirty = false;
            self.forms.forward_item = None;
            if let Some(entry) = self.state.drafts.get_mut(&self.active_conversation_key) {
                entry.draft_text.clear();
                entry.attachment_paths.clear();
            }
        }
        if cmd == commands::ASSISTANT_OPEN && !self.state.last_notice_is_error {
            if let Some((_id, text)) = self.state.last_opened_text.take() {
                self.forms.opened_text_title = "消息全文".to_owned();
                self.forms.opened_text_body = text;
                self.sheet = SheetKind::OpenedText;
                self.pending_open_sheet = true;
            }
        }
        if cmd == commands::ASSISTANT_PREFERENCES_UPDATE && !self.state.last_notice_is_error {
            self.forms.draft_dirty = false;
            self.set_notice("草稿已保存。", false);
        }
        if cmd == commands::PAIR_IMPORT && !self.state.last_notice_is_error {
            self.forms.pair_code_input.clear();
            self.set_sheet_feedback(self.state.last_notice.clone(), false);
        }
        if cmd == commands::ASSISTANT_LINK_IMPORT && !self.state.last_notice_is_error {
            self.forms.link_code_input.clear();
            self.set_sheet_feedback("已加入共享会话。", false);
        }
        if matches!(
            cmd,
            commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN
                | commands::CLOUD_ACCOUNTS_AUTHORIZE_STATUS
                | commands::CLOUD_ACCOUNTS_AUTHORIZE_CANCEL
                | commands::CLOUD_ACCOUNTS_AUTHORIZE_COMPLETE
        ) && self.state.meta.error.is_empty()
        {
            self.forms.cloud_page = CloudSubPage::Authorization;
        }
        if cmd == commands::CLOUD_ACCOUNTS_FOLDERS {
            self.forms.cloud_page = CloudSubPage::Folders;
        }
        if cmd == commands::CLOUD_ACCOUNTS_INSPECT {
            if self.forms.cloud_policy_mode.is_empty() {
                self.forms.cloud_policy_mode = self.state.cloud.mode_or_auto().to_owned();
            }
            if self.forms.cloud_default_choice.is_empty() {
                self.forms.cloud_default_choice = self
                    .state
                    .cloud
                    .default_account_id
                    .clone()
                    .unwrap_or_default();
            }
        }
        if is_legacy_inspect && !self.forms.adv_settings_seeded {
            self.forms.adv_settings_seeded = true;
            self.forms.adv_receive_dir = self.state.legacy.receive_directory.clone();
            self.forms.adv_device_id = self.state.legacy.local_device_id.clone();
            self.forms.adv_listen_ip = self.state.legacy.listen_address.clone();
            self.forms.adv_max_gib_text = self.state.legacy.max_receive_gib.max(1).to_string();
            self.forms.adv_webdav_url = self.state.legacy.web_dav_url.clone();
            self.forms.adv_webdav_user = self.state.legacy.username.clone();
            if self.forms.adv_peer_id.is_empty()
                && let Some(first) = self.state.legacy.peers.first()
            {
                self.forms.adv_peer_id = first.device_id.clone();
            }
        }
        if cmd == commands::DROP_CREATE && !self.state.last_notice_is_error {
            self.forms.drop_file_path.clear();
        }
        if cmd == commands::ASSISTANT_STORAGE_CLEAN && !self.state.last_notice_is_error {
            self.forms.storage_selected.clear();
        }
        if cmd == commands::PEERS_REMOVE && !self.state.last_notice_is_error {
            self.forms.confirm_remove_peer = false;
        }
        if cmd == commands::CLOUD_IMPORT && !self.state.last_notice_is_error {
            self.forms.adv_cloud_code_input.clear();
        }
        if cmd == commands::CONFIGURE && !self.state.last_notice_is_error {
            self.forms.adv_webdav_pass.clear();
        }
        if cmd == commands::OPENLIST_STOP {
            self.forms.adv_webdav_pass.clear();
        }
    }

    fn poll_file_dialogs(&mut self, ui: &mut Ui<'_>) {
        match ui.file_dialog_outcome(FILE_DIALOG_ATTACH_FILES) {
            Some(FileDialogOutcome::Chosen(paths)) => {
                let added = add_unique_paths(&mut self.forms.attachments, paths);
                if added > 0 {
                    self.forms.draft_dirty = true;
                    let msg = self.attachment_notice("添加", added, "个文件");
                    self.set_notice(msg, false);
                }
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.set_notice("未能打开系统文件选择框，可直接把文件拖入窗口。", true);
            }
            _ => {}
        }
        match ui.file_dialog_outcome(FILE_DIALOG_ATTACH_IMAGES) {
            Some(FileDialogOutcome::Chosen(paths)) => {
                let added = add_unique_paths(&mut self.forms.attachments, paths);
                if added > 0 {
                    self.forms.draft_dirty = true;
                    let msg = self.attachment_notice("添加", added, "张图片");
                    self.set_notice(msg, false);
                }
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.set_notice("未能打开图片选择框，可直接把图片拖入窗口。", true);
            }
            _ => {}
        }
        match ui.file_dialog_outcome(FILE_DIALOG_RECEIVE_DIR) {
            Some(FileDialogOutcome::Chosen(paths)) => {
                if let Some(dir) = paths.first() {
                    let text = dir.to_string_lossy().into_owned();
                    if !text.is_empty() {
                        self.forms.adv_receive_dir = text.clone();
                        self.emit(commands::CONFIGURE, json!({ "receiveDirectory": text }));
                    }
                }
            }
            Some(FileDialogOutcome::Unavailable) => {
                let msg = "未能打开文件夹选择框，可在“接收设置”中直接填写保存路径。";
                if self.sheet == SheetKind::Receive {
                    self.set_sheet_feedback(msg, true);
                } else {
                    self.set_notice(msg, true);
                }
            }
            _ => {}
        }
        match ui.file_dialog_outcome(FILE_DIALOG_DROP_FILE) {
            Some(FileDialogOutcome::Chosen(paths)) => {
                if let Some(file) = paths.first() {
                    self.forms.drop_file_path = file.to_string_lossy().into_owned();
                }
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.set_sheet_feedback("未能打开文件选择框，可直接把文件拖入窗口或填写路径。", true);
            }
            _ => {}
        }
        match ui.file_dialog_outcome(FILE_DIALOG_ADVANCED_FILES) {
            Some(FileDialogOutcome::Chosen(paths)) => {
                let added = add_unique_paths(&mut self.forms.adv_files, paths);
                if added > 0 {
                    self.set_notice(
                        format!("已添加 {added} 个文件（共 {} 个）。", self.forms.adv_files.len()),
                        false,
                    );
                }
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.set_notice("未能打开系统文件选择框，可直接把文件拖入窗口。", true);
            }
            _ => {}
        }
    }

    fn handle_dropped_files(&mut self, ui: &mut Ui<'_>) {
        let dropped = ui.dropped_files();
        if dropped.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = dropped.to_vec();
        if self.advanced_mode {
            let added = add_unique_paths(&mut self.forms.adv_files, &paths);
            if added > 0 {
                self.set_notice(
                    format!("已拖入 {added} 个文件（共 {} 个）。", self.forms.adv_files.len()),
                    false,
                );
            }
        } else if self.sheet == SheetKind::WebDrop {
            if let Some(first) = paths.iter().find(|p| p.is_file()) {
                self.forms.drop_file_path = first.to_string_lossy().into_owned();
            }
        } else {
            let added = add_unique_paths(&mut self.forms.attachments, &paths);
            if added > 0 {
                self.forms.draft_dirty = true;
                let msg = self.attachment_notice("拖入", added, "个附件");
                self.set_notice(msg, false);
            }
        }
    }
}

fn satisfied_mask(cmd: &str) -> u8 {
    match cmd {
        commands::ASSISTANT_INSPECT | commands::ASSISTANT_SYNC => REFRESH_ASSISTANT,
        commands::INSPECT => REFRESH_LEGACY,
        commands::CLOUD_ACCOUNTS_INSPECT
        | commands::CLOUD_ACCOUNTS_DEFAULT
        | commands::CLOUD_ACCOUNTS_PAUSE
        | commands::CLOUD_ACCOUNTS_DISCONNECT
        | commands::CLOUD_ACCOUNTS_DIRECTORY
        | commands::CLOUD_ACCOUNTS_PREFERENCES => REFRESH_CLOUD,
        _ => 0,
    }
}

fn values_eq_except_meta(a: &Value, b: &Value) -> bool {
    let (Some(ma), Some(mb)) = (a.as_object(), b.as_object()) else { return a == b };
    let keep = |k: &str| !matches!(k, "_event" | "_busy");
    ma.keys().filter(|k| keep(k.as_str())).count() == mb.keys().filter(|k| keep(k.as_str())).count()
        && ma.iter().filter(|(k, _)| keep(k.as_str())).all(|(k, v)| mb.get(k) == Some(v))
}

fn event_u64(v: &Value, key: &str) -> Option<u64> {
    let val = v.get(key)?;
    val.as_u64().or_else(|| val.as_f64().filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0).map(|n| n as u64))
}

fn add_unique_paths(target: &mut Vec<String>, incoming: &[PathBuf]) -> usize {
    let mut added = 0;
    for path in incoming {
        if path.is_dir() {
            continue;
        }
        let s = path.to_string_lossy().into_owned();
        if s.is_empty() || target.iter().any(|existing| existing == &s) {
            continue;
        }
        target.push(s);
        added += 1;
    }
    added
}

pub(crate) fn draw_status_dot(ui: &mut Ui<'_>, live: bool) {
    let t = ui.theme();
    let color = if live { t.success } else { t.muted_foreground };
    ui.canvas(8, 8).paint(|p| {
        let (w, h) = p.size();
        p.rounded(Rect::new(0.0, 0.0, w, h), h / 2.0, color);
    });
}

pub(crate) fn draw_file_badge(ui: &mut Ui<'_>, label: &str, is_image: bool) {
    let t = ui.theme();
    let (bg, fg) = match label {
        "APK" => (t.success.alpha(0.14), t.success),
        "PDF" => (t.warning.alpha(0.16), t.warning),
        "ZIP" | "7Z" | "RAR" | "TAR" | "GZ" => (t.muted, t.muted_foreground),
        _ if is_image || label == "IMG" => (t.accent.alpha(0.14), t.accent),
        _ => (t.secondary, t.secondary_foreground),
    };
    ui.row()
        .size(38, 38)
        .rounded_md()
        .bg(bg)
        .center()
        .children(|ui| {
            ui.text(label).text_size(10).font_bold().text_color(fg);
        });
}

pub(crate) fn draw_qr_code(ui: &mut Ui<'_>, code: &str, max_px: f32) {
    let Some(matrix) = qr::encode_bytes(code.as_bytes()) else {
        ui.alert("连接码较长，暂不生成二维码，请直接复制文本。").warning();
        return;
    };
    let quiet = 3usize;
    let total = matrix.size + quiet * 2;
    let side = max_px.max(160.0).min(240.0);
    let cell = (side / total as f32).floor().max(2.0);
    let canvas_px = cell * total as f32;
    let white = Color::hex(0xffffff);
    let black = Color::hex(0x000000);

    ui.row()
        .p(8)
        .bg(white)
        .bordered()
        .rounded_lg()
        .center()
        .children(|ui| {
            ui.canvas(canvas_px, canvas_px).paint(|p| {
                let (w, h) = p.size();
                p.rect(Rect::new(0.0, 0.0, w, h), white);
                for y in 0..matrix.size {
                    for x in 0..matrix.size {
                        if matrix.get(x, y) {
                            let rx = (x + quiet) as f32 * cell;
                            let ry = (y + quiet) as f32 * cell;
                            p.rect(Rect::new(rx, ry, cell, cell), black);
                        }
                    }
                }
            });
        });
}

pub(crate) fn draw_notice_bar(
    ui: &mut Ui<'_>,
    message: &str,
    is_error: bool,
    on_dismiss: &mut bool,
) {
    if message.is_empty() {
        return;
    }
    let alert = ui.alert(message).closable();
    let closed = if is_error {
        alert.danger().closed()
    } else {
        alert.primary().closed()
    };
    if closed {
        *on_dismiss = true;
    }
}

pub(crate) fn draw_attachment_summary(ui: &mut Ui<'_>, paths: &[String]) -> Option<usize> {
    let mut remove_idx = None;
    ui.row().w_fill().gap(6).children(|ui| {
        ui.text(format!("待发送 {} 个文件", paths.len()))
            .text_sm()
            .muted();
    });
    for (idx, path) in paths.iter().enumerate() {
        let name = crate::model::file_name_of(path);
        let size_label = std::fs::metadata(path)
            .ok()
            .map(|m| format_size(m.len() as i64))
            .unwrap_or_else(|| "路径待校验".to_owned());
        ui.key(("att", idx, path.as_str()), |ui| {
            ui.row()
                .w_fill()
                .px(8)
                .py(4)
                .gap(8)
                .bg_muted()
                .rounded_md()
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::File).size(14);
                    ui.text(name).text_sm().truncate().w_fill();
                    ui.text(size_label).text_sm().muted();
                    if ui
                        .button("移除")
                        .icon(IconName::Close)
                        .ghost()
                        .small()
                        .icon_only()
                        .tooltip("移除此附件")
                        .clicked()
                    {
                        remove_idx = Some(idx);
                    }
                });
        });
    }
    remove_idx
}

pub(crate) fn sheet_side(ui: &Ui<'_>) -> Side {
    let (w, _) = ui.window_size();
    if w >= WIDE_BREAKPOINT {
        Side::Right
    } else {
        Side::Bottom
    }
}

pub(crate) fn spacer_line_label(ui: &mut Ui<'_>, label: &str, value: &str) {
    ui.row()
        .w_fill()
        .justify_between()
        .gap(8)
        .items_center()
        .children(|ui| {
            ui.text(label).text_sm().muted();
            ui.text(value).text_sm().truncate();
        });
}

pub(crate) fn draw_receive_settings_fields(
    page: &mut Page,
    ui: &mut Ui<'_>,
    in_sheet: bool,
) {
    ui.row().w_fill().gap(6).items_end().children(|ui| {
        ui.field("收件 / 下载保存路径").children(|ui| {
            ui.text_input(&mut page.forms.adv_receive_dir)
                .placeholder("选择或输入本地绝对路径")
                .w_fill();
        });
        if ui
            .button("选目录")
            .icon(IconName::FolderOpen)
            .outline()
            .small()
            .clicked()
        {
            ui.show_file_dialog(
                FILE_DIALOG_RECEIVE_DIR,
                FileDialog::open_folder().title("选择接收文件夹"),
            );
        }
    });
    if in_sheet {
        ui.field("本机收件箱名称").children(|ui| {
            ui.text_input(&mut page.forms.adv_device_id).w_fill();
        });
        ui.field("本机 Tailscale IP").children(|ui| {
            ui.text_input(&mut page.forms.adv_listen_ip)
                .placeholder("留空自动识别")
                .w_fill();
        });
        ui.field("接收上限 (GiB)").children(|ui| {
            ui.text_input(&mut page.forms.adv_max_gib_text)
                .placeholder("1–1024")
                .w(120);
        });
    } else {
        ui.row().w_fill().gap(8).children(|ui| {
            ui.field("本机收件箱名称").children(|ui| {
                ui.text_input(&mut page.forms.adv_device_id).w(180);
            });
            ui.field("本机 Tailscale IP").children(|ui| {
                ui.text_input(&mut page.forms.adv_listen_ip)
                    .placeholder("留空自动识别")
                    .w(180);
            });
            ui.field("接收上限 (GiB)").children(|ui| {
                ui.text_input(&mut page.forms.adv_max_gib_text)
                    .placeholder("1–1024")
                    .w(90);
            });
        });
    }
    if ui
        .button("保存设置")
        .primary()
        .small()
        .disabled(page.state.meta.busy)
        .clicked()
    {
        match page.build_receive_settings_args() {
            Ok(args) => {
                if in_sheet {
                    page.clear_sheet_feedback();
                }
                page.emit(commands::CONFIGURE, args);
            }
            Err(msg) => {
                if in_sheet {
                    page.set_sheet_feedback(msg, true);
                } else {
                    page.set_notice(msg, true);
                }
            }
        }
    }
}

pub(crate) fn copy_code_button(ui: &mut Ui<'_>, label: &str, value: &str) -> bool {
    if ui.button(label).icon(IconName::Copy).outline().small().clicked() {
        ui.copy_text(value);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_unique_paths_deduplicates_and_skips_empty() {
        let mut target = vec!["a.txt".to_owned()];
        let incoming = [
            PathBuf::from("a.txt"),
            PathBuf::from(""),
            PathBuf::from("b.txt"),
            PathBuf::from("b.txt"),
        ];
        let added = add_unique_paths(&mut target, &incoming);
        assert_eq!(added, 1);
        assert_eq!(target, vec!["a.txt".to_owned(), "b.txt".to_owned()]);
    }

    #[test]
    fn assistant_open_requests_sheet_dialog_open() {
        let mut page = Page::new();
        page.state.last_opened_text = Some(("item-1".to_owned(), "全文内容".to_owned()));
        page.after_snapshot_applied(commands::ASSISTANT_OPEN);
        assert_eq!(page.sheet, SheetKind::OpenedText);
        assert!(page.pending_open_sheet);
        assert_eq!(page.forms.opened_text_body, "全文内容");
    }

    #[test]
    fn send_success_clears_composer_and_draft_state() {
        let mut page = Page::new();
        page.active_conversation_key = "shared:1".to_owned();
        page.forms.composer_text = "hello".to_owned();
        page.forms.attachments = vec!["a.txt".to_owned()];
        page.forms.draft_dirty = true;
        page.state.last_notice_is_error = false;
        page.after_snapshot_applied(commands::ASSISTANT_SEND);
        assert!(page.forms.composer_text.is_empty());
        assert!(page.forms.attachments.is_empty());
        assert!(!page.forms.draft_dirty);
    }

    #[test]
    fn cloud_authorize_transitions_open_authorization_subpage() {
        let mut page = Page::new();
        page.state.last_notice_is_error = false;
        page.after_snapshot_applied(commands::CLOUD_ACCOUNTS_AUTHORIZE_COMPLETE);
        assert_eq!(page.forms.cloud_page, CloudSubPage::Authorization);
        page.forms.cloud_page = CloudSubPage::AuthIntro;
        page.after_snapshot_applied(commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN);
        assert_eq!(page.forms.cloud_page, CloudSubPage::Authorization);
    }

    #[test]
    fn offscreen_cloud_auth_intro_emits_provider_and_optional_account_only() {
        use cpui::accesskit::{Action, ActionRequest, Role, TreeId};
        use cpui::{App, Context, Offscreen, Theme};

        struct Host {
            page: Page,
            snapshot: Value,
            emitted: Vec<(String, Value)>,
        }
        impl App for Host {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                    self.emitted.push(cmd);
                }
            }
        }

        let click_label = |ctx: &mut Context, target: &mut Offscreen, host: &mut Host, label: &str| {
            let tree = ctx.accessibility();
            let (node_id, _) = tree
                .nodes
                .iter()
                .find(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
                .unwrap_or_else(|| panic!("missing button '{label}'"));
            assert!(ctx.accessibility_action(ActionRequest {
                action: Action::Click,
                target_tree: TreeId::ROOT,
                target_node: *node_id,
                data: None,
            }));
            ctx.frame(target, host);
        };

        let mut target = Offscreen::new(960.0, 680.0, 1.0).expect("offscreen target");
        let mut theme=Theme::light();
        theme.motion=0.;
        let mut ctx = Context::new(theme);
        let mut host = Host {
            page: Page::new(),
            snapshot: json!({
                "_command": commands::CLOUD_ACCOUNTS_INSPECT,
                "providers": [{ "id": "quark", "name": "夸克网盘", "authorizationAvailable": false }],
                "accounts": [{
                    "id": "acc-1",
                    "providerId": "quark",
                    "displayName": "我的夸克",
                    "status": "ready",
                    "folderId": "/m/MPT-1",
                    "folderName": "MPT-1",
                    "capacity": 10737418240i64
                }],
                "preferences": { "defaultAccountId": "acc-1", "mode": "auto", "transferAvailable": false }
            }),
            emitted: Vec::new(),
        };
        host.page.state.apply_snapshot(&host.snapshot);
        host.page.forms.cloud_provider_id = "quark".to_owned();
        host.page.forms.cloud_account_id = "acc-1".to_owned();
        host.page.sheet = SheetKind::CloudAccounts;
        host.page.forms.cloud_page = CloudSubPage::AuthIntro;
        host.page.pending_open_sheet = true;
        // The dialog is scheduled during the first pass and laid out on the next.
        for _ in 0..3 { ctx.frame(&mut target, &mut host); }

        click_label(&mut ctx, &mut target, &mut host, "发起授权");
        assert_eq!(
            host.emitted.last(),
            Some(&(
                commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN.to_owned(),
                json!({ "providerId": "quark", "accountId": "acc-1" }),
            ))
        );

        // Once parent begins the operation, UI enters waiting state with zero secret inputs.
        host.snapshot = json!({
            "_command": commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN,
            "operationId": "0123456789abcdef0123456789abcdef",
            "providerId": "quark",
            "accountId": "acc-1",
            "state": "waiting",
            "authorizationUrl": "https://pan.quark.cn/?token=MUST_NOT_DISPLAY#secret",
            "recovery": "请在外部登录窗口完成授权。"
        });
        ctx.frame(&mut target, &mut host);
        let tree = ctx.accessibility();
        assert!(!tree.nodes.iter().any(|(_, n)| {
            matches!(
                n.role(),
                Role::PasswordInput | Role::TextInput | Role::MultilineTextInput
            )
        }));
        assert!(!tree.nodes.iter().any(|(_, n)| {
            n.value().is_some_and(|v| v.contains("MUST_NOT_DISPLAY"))
                || n.label().is_some_and(|l| l.contains("MUST_NOT_DISPLAY"))
        }));

        // Checking status and cancelling pass only operationId.
        click_label(&mut ctx, &mut target, &mut host, "检查登录结果");
        assert_eq!(
            host.emitted.last(),
            Some(&(
                commands::CLOUD_ACCOUNTS_AUTHORIZE_STATUS.to_owned(),
                json!({ "operationId": "0123456789abcdef0123456789abcdef" }),
            ))
        );
        click_label(&mut ctx, &mut target, &mut host, "取消授权");
        assert_eq!(
            host.emitted.last(),
            Some(&(
                commands::CLOUD_ACCOUNTS_AUTHORIZE_CANCEL.to_owned(),
                json!({ "operationId": "0123456789abcdef0123456789abcdef" }),
            ))
        );

        // Re-login from Manage preserves accountId.
        host.page.forms.cloud_page = CloudSubPage::Manage;
        host.page.forms.cloud_account_id = "acc-1".to_owned();
        host.page.forms.cloud_provider_id.clear();
        ctx.frame(&mut target, &mut host);
        click_label(&mut ctx, &mut target, &mut host, "重新登录");
        assert_eq!(host.page.forms.cloud_page, CloudSubPage::AuthIntro);
        assert_eq!(host.page.forms.cloud_account_id, "acc-1");
        assert_eq!(host.page.forms.cloud_provider_id, "quark");

        // Fresh provider flow omits accountId.
        host.page.forms.cloud_account_id.clear();
        ctx.frame(&mut target, &mut host);
        click_label(&mut ctx, &mut target, &mut host, "发起授权");
        assert_eq!(
            host.emitted.last(),
            Some(&(
                commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN.to_owned(),
                json!({ "providerId": "quark" }),
            ))
        );
    }

    #[test]
    fn cloud_provider_is_accessible_and_selectable() {
        use cpui::accesskit::{Action, ActionRequest, Node, NodeId, Role, TreeId, TreeUpdate};
        use cpui::{App, Context, Key, Offscreen, Theme, Ui};

        struct Host {
            page: Page,
            snapshot: Value,
            emitted: Vec<(String, Value)>,
        }
        impl App for Host {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                    self.emitted.push(cmd);
                }
            }
        }

        fn find_provider_button<'a>(tree: &'a TreeUpdate, label: &str) -> (NodeId, &'a Node) {
            tree.nodes
                .iter()
                .find(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
                .map(|(id, node)| (*id, node))
                .unwrap_or_else(|| panic!("missing Role::Button for provider '{label}'"))
        }

        let assert_no_cookies = |tree: &TreeUpdate, secrets: &[&str]| {
            for (_, node) in &tree.nodes {
                let rendered = format!("{node:?}");
                for secret in secrets {
                    assert!(
                        !rendered.contains(secret),
                        "cookie/secret leaked into accessibility tree"
                    );
                }
            }
        };

        let secrets = [
            "MUST_NOT_LEAK_COOKIE_1",
            "MUST_NOT_LEAK_COOKIE_2",
            "MUST_NOT_LEAK_COOKIE_3",
        ];
        let mut target = Offscreen::new(960.0, 680.0, 1.0).expect("offscreen target");
        let mut theme = Theme::light();
        theme.motion = 0.0;
        let mut ctx = Context::new(theme);
        let mut host = Host {
            page: Page::new(),
            snapshot: json!({
                "_command": commands::CLOUD_ACCOUNTS_INSPECT,
                "providers": [
                    {
                        "id": "quark",
                        "name": "夸克网盘",
                        "authorizationAvailable": true,
                        "cookie": "sid=MUST_NOT_LEAK_COOKIE_1",
                        "unavailableReason": "cookie=MUST_NOT_LEAK_COOKIE_2"
                    },
                    {
                        "id": "baidu",
                        "name": "百度网盘",
                        "authorizationAvailable": false,
                        "unavailableReason": "当前未开放百度网盘授权",
                        "cookies": ["MUST_NOT_LEAK_COOKIE_3"]
                    }
                ],
                "accounts": [],
                "preferences": {
                    "defaultAccountId": null,
                    "mode": "auto",
                    "transferAvailable": false
                }
            }),
            emitted: Vec::new(),
        };
        host.page.state.apply_snapshot(&host.snapshot);
        host.page.sheet = SheetKind::CloudAccounts;
        host.page.forms.cloud_page = CloudSubPage::Providers;
        host.page.forms.cloud_account_id = "stale-acc".to_owned();
        host.page.pending_open_sheet = true;
        for _ in 0..3 {
            ctx.frame(&mut target, &mut host);
        }

        // Verify both rows are real AccessKit buttons with distinct ids, bounds, and descriptions.
        let tree = ctx.accessibility();
        assert_no_cookies(&tree, &secrets);
        let (quark_id, quark_node) = find_provider_button(&tree, "夸克网盘");
        assert_eq!(quark_node.description(), Some("登录并确认授权"));
        assert!(quark_node.supports_action(Action::Click));
        assert!(quark_node.supports_action(Action::Focus));
        let quark_bounds = quark_node.bounds().expect("quark bounds");
        assert!(quark_bounds.x1 > quark_bounds.x0 && quark_bounds.y1 > quark_bounds.y0);

        let (baidu_id, baidu_node) = find_provider_button(&tree, "百度网盘");
        assert_eq!(baidu_node.description(), Some("查看连接条件"));
        assert!(baidu_node.supports_action(Action::Click));
        assert!(baidu_node.supports_action(Action::Focus));
        let baidu_bounds = baidu_node.bounds().expect("baidu bounds");
        assert!(baidu_bounds.x1 > baidu_bounds.x0 && baidu_bounds.y1 > baidu_bounds.y0);
        assert_ne!(quark_id, baidu_id);

        for hidden in ["夸克网盘", "百度网盘", "登录并确认授权", "查看连接条件"] {
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|(_, n)| n.role() == Role::Label && n.value() == Some(hidden)),
                "provider text '{hidden}' should be collapsed under its Role::Button"
            );
        }

        // Keyboard focus + Tab navigation + Space selects the second provider.
        assert!(ctx.accessibility_action(ActionRequest {
            action: Action::Focus,
            target_tree: TreeId::ROOT,
            target_node: quark_id,
            data: None,
        }));
        ctx.frame(&mut target, &mut host);
        assert_eq!(ctx.accessibility().focus, quark_id);

        ctx.input.push_key(Key::Tab);
        ctx.frame(&mut target, &mut host);
        assert_eq!(ctx.accessibility().focus, baidu_id);

        ctx.input.push_key(Key::Space);
        ctx.frame(&mut target, &mut host);
        assert_eq!(host.page.forms.cloud_page, CloudSubPage::AuthIntro);
        assert_eq!(host.page.forms.cloud_provider_id, "baidu");
        assert!(host.page.forms.cloud_account_id.is_empty());
        assert!(host.emitted.is_empty());
        let tree = ctx.accessibility();
        assert_no_cookies(&tree, &secrets);
        assert!(tree.nodes.iter().any(|(_, n)| {
            n.role() == Role::Button && n.label() == Some("发起授权")
        }));
        assert!(tree.nodes.iter().any(|(_, n)| {
            n.role() == Role::Alert && n.value() == Some("当前未开放百度网盘授权")
        }));

        // Keyboard Enter selects the focused first provider.
        host.page.forms.cloud_page = CloudSubPage::Providers;
        host.page.forms.cloud_provider_id.clear();
        host.page.forms.cloud_account_id = "stale-acc-2".to_owned();
        ctx.frame(&mut target, &mut host);
        let (quark_id, _) = find_provider_button(&ctx.accessibility(), "夸克网盘");
        assert!(ctx.accessibility_action(ActionRequest {
            action: Action::Focus,
            target_tree: TreeId::ROOT,
            target_node: quark_id,
            data: None,
        }));
        ctx.frame(&mut target, &mut host);
        assert_eq!(ctx.accessibility().focus, quark_id);
        ctx.input.push_key(Key::Enter);
        ctx.frame(&mut target, &mut host);
        assert_eq!(host.page.forms.cloud_page, CloudSubPage::AuthIntro);
        assert_eq!(host.page.forms.cloud_provider_id, "quark");
        assert!(host.page.forms.cloud_account_id.is_empty());
        assert!(host.emitted.is_empty());
        assert_no_cookies(&ctx.accessibility(), &secrets);

        // AccessKit Click selects the provider.
        host.page.forms.cloud_page = CloudSubPage::Providers;
        host.page.forms.cloud_provider_id.clear();
        host.page.forms.cloud_account_id = "stale-acc-3".to_owned();
        ctx.frame(&mut target, &mut host);
        let (quark_id, _) = find_provider_button(&ctx.accessibility(), "夸克网盘");
        assert!(ctx.accessibility_action(ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: quark_id,
            data: None,
        }));
        ctx.frame(&mut target, &mut host);
        assert_eq!(host.page.forms.cloud_page, CloudSubPage::AuthIntro);
        assert_eq!(host.page.forms.cloud_provider_id, "quark");
        assert!(host.page.forms.cloud_account_id.is_empty());
        assert!(host.emitted.is_empty());
        assert_no_cookies(&ctx.accessibility(), &secrets);

        // Pointer click inside the row bounds selects the provider.
        host.page.forms.cloud_page = CloudSubPage::Providers;
        host.page.forms.cloud_provider_id.clear();
        host.page.forms.cloud_account_id = "stale-acc-4".to_owned();
        ctx.frame(&mut target, &mut host);
        let tree = ctx.accessibility();
        let (_, baidu_node) = find_provider_button(&tree, "百度网盘");
        let b = baidu_node.bounds().expect("baidu bounds");
        ctx.input.pointer = Some((((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32));
        ctx.input.pressed = true;
        ctx.frame(&mut target, &mut host);
        ctx.input.released = true;
        ctx.frame(&mut target, &mut host);
        assert_eq!(host.page.forms.cloud_page, CloudSubPage::AuthIntro);
        assert_eq!(host.page.forms.cloud_provider_id, "baidu");
        assert!(host.page.forms.cloud_account_id.is_empty());
        assert!(host.emitted.is_empty());
        assert_no_cookies(&ctx.accessibility(), &secrets);
    }

    #[test]
    fn initial_transfer_local_actions() {
        use cpui::accesskit::{Action, ActionRequest, Role, TreeId};
        use cpui::{App, Context, FileDialogKind, FrameOutput, Offscreen, Theme};

        struct TempDir(PathBuf);
        impl TempDir {
            fn new() -> Self {
                let path = std::env::temp_dir().join(format!(
                    "mpt-ft-local-actions-{}",
                    std::process::id()
                ));
                let _ = std::fs::remove_dir_all(&path);
                std::fs::create_dir_all(&path).expect("create temp dir");
                Self(path)
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        struct Host {
            page: Page,
            snapshot: Value,
            emitted: Vec<(String, Value)>,
        }
        impl App for Host {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                    self.emitted.push(cmd);
                }
            }
        }

        let click_label =
            |ctx: &mut Context, target: &mut Offscreen, host: &mut Host, label: &str| -> FrameOutput {
                let tree = ctx.accessibility();
                let (node_id, _) = tree
                    .nodes
                    .iter()
                    .find(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
                    .unwrap_or_else(|| panic!("missing button '{label}'"));
                assert!(ctx.accessibility_action(ActionRequest {
                    action: Action::Click,
                    target_tree: TreeId::ROOT,
                    target_node: *node_id,
                    data: None,
                }));
                ctx.frame(target, host)
            };

        let temp = TempDir::new();
        let receive_dir = temp.0.join("incoming");
        std::fs::create_dir_all(&receive_dir).expect("create receive dir");
        let sample_file = temp.0.join("report.txt");
        std::fs::write(&sample_file, b"local pick fixture").expect("write sample file");
        let receive_dir_str = receive_dir.to_string_lossy().into_owned();
        let sample_file_str = sample_file.to_string_lossy().into_owned();

        let mut target = Offscreen::new(960.0, 680.0, 1.0).expect("offscreen target");
        let mut theme = Theme::light();
        theme.motion = 0.0;
        let mut ctx = Context::new(theme);
        let mut host = Host {
            page: Page::new(),
            snapshot: json!({
                "_command": commands::INSPECT,
                "_busy": false,
                "localDeviceId": "pc-a1b2c3d4",
                "localName": "Desktop",
                "receiving": false,
                "tailnetListener": false,
                "openListRunning": false,
                "adminUrl": "",
                "busy": false,
                "settings": {
                    "deviceId": "pc-a1b2c3d4",
                    "receiveDirectory": receive_dir_str,
                    "listenAddress": "",
                    "webDavUrl": "",
                    "username": "",
                    "maxReceiveGiB": 20,
                    "peers": []
                },
                "peers": [],
                "cloud": { "configured": false, "reachable": false, "message": "" }
            }),
            emitted: Vec::new(),
        };

        // Initial frame must render local receive controls and file picker without auto-starting
        // a listener or upload, and without showing dead-end/admin/missing-runtime messaging.
        let initial_out = ctx.frame(&mut target, &mut host);
        assert!(initial_out.drawn);
        assert!(host.emitted.is_empty());

        let tree = ctx.accessibility();
        assert!(tree.nodes.iter().any(|(_, n)| {
            n.value().is_some_and(|v| v.contains("本机接收：已暂停"))
        }));
        assert!(tree.nodes.iter().any(|(_, n)| {
            n.value().is_some_and(|v| v.contains("未连接其他设备") && v.contains("添加设备"))
        }));
        for forbidden in ["尚未加载会话", "未安装", "缺失", "管理员", "UAC"] {
            assert!(
                !tree.nodes.iter().any(|(_, n)| {
                    n.value().is_some_and(|v| v.contains(forbidden))
                        || n.label().is_some_and(|l| l.contains(forbidden))
                }),
                "unexpected dead-end or privileged text '{forbidden}'"
            );
        }
        for label in ["允许接收", "接收设置", "文件"] {
            assert!(
                tree.nodes
                    .iter()
                    .any(|(_, n)| n.role() == Role::Button && n.label() == Some(label)),
                "expected initial button '{label}'"
            );
        }

        // Local receive toggle directly emits the real receive command.
        click_label(&mut ctx, &mut target, &mut host, "允许接收");
        assert_eq!(
            host.emitted,
            vec![(commands::RECEIVE_START.to_owned(), json!({}))]
        );
        host.emitted.clear();

        // Actual send file picker opens directly on initial page without server setup or peer.
        let picker_out = click_label(&mut ctx, &mut target, &mut host, "文件");
        let (dialog_id, dialog) = picker_out.file_dialog.expect("file picker dialog");
        assert_eq!(dialog.kind, FileDialogKind::OpenFiles);
        assert_eq!(dialog.title.as_deref(), Some("选择要发送的文件"));

        ctx.input.file_dialog = Some((dialog_id, vec![sample_file.clone()]));
        ctx.frame(&mut target, &mut host);
        assert_eq!(host.page.forms.attachments, vec![sample_file_str]);
        assert!(host.emitted.is_empty());
        assert!(ctx.accessibility().nodes.iter().any(|(_, n)| {
            n.value()
                .is_some_and(|v| v.contains("仅暂存本机") && v.contains("添加设备"))
        }));

        // Opening receive settings reuses established settings/limit fields seeded from inspect.
        click_label(&mut ctx, &mut target, &mut host, "接收设置");
        for _ in 0..2 {
            ctx.frame(&mut target, &mut host);
        }
        assert_eq!(host.page.sheet, SheetKind::Receive);
        assert_eq!(host.page.forms.adv_receive_dir, receive_dir_str);
        assert_eq!(host.page.forms.adv_device_id, "pc-a1b2c3d4");
        assert_eq!(host.page.forms.adv_max_gib_text, "20");
        assert!(host.emitted.is_empty());

        let folder_out = click_label(&mut ctx, &mut target, &mut host, "选目录");
        let (_, folder_dialog) = folder_out.file_dialog.expect("receive folder dialog");
        assert_eq!(folder_dialog.kind, FileDialogKind::OpenFolder);
        assert_eq!(folder_dialog.title.as_deref(), Some("选择接收文件夹"));

        // Invalid limit must not emit configure or claim success.
        host.page.forms.adv_max_gib_text = "0".to_owned();
        ctx.frame(&mut target, &mut host);
        click_label(&mut ctx, &mut target, &mut host, "保存设置");
        assert!(host.emitted.is_empty());
        assert!(host.page.sheet_feedback_warning);
        assert!(host.page.sheet_feedback.contains("1 到 1024"));

        // Valid limit emits configure with established settings/limit fields.
        host.page.forms.adv_max_gib_text = "12".to_owned();
        ctx.frame(&mut target, &mut host);
        click_label(&mut ctx, &mut target, &mut host, "保存设置");
        assert_eq!(
            host.emitted,
            vec![(
                commands::CONFIGURE.to_owned(),
                json!({
                    "deviceId": "pc-a1b2c3d4",
                    "receiveDirectory": receive_dir_str,
                    "listenAddress": "",
                    "maxReceiveGiB": 12
                }),
            )]
        );
    }
}
