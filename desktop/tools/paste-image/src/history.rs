//! Upload history persistence matching legacy `upload-history.json` schema and safety rules.

use crate::settings::write_file_atomically;
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const MAX_HISTORY_ITEMS: usize = 20;
pub const HISTORY_FILE_NAME: &str = "upload-history.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UploadHistoryItem {
    #[serde(rename = "RemotePath", alias = "remotePath")]
    pub remote_path: String,
    #[serde(rename = "LocalPreviewPath", alias = "localPreviewPath")]
    pub local_preview_path: String,
    #[serde(rename = "UploadedAt", alias = "uploadedAt")]
    pub uploaded_at: DateTime<Utc>,
    #[serde(rename = "Width", alias = "width")]
    pub width: i32,
    #[serde(rename = "Height", alias = "height")]
    pub height: i32,
    #[serde(rename = "SizeBytes", alias = "sizeBytes")]
    pub size_bytes: i64,
}

#[derive(Debug, Clone)]
pub struct HistoryReadResult {
    pub items: Vec<UploadHistoryItem>,
    pub read_failed: bool,
}

impl HistoryReadResult {
    pub fn empty() -> Self {
        Self {
            items: Vec::new(),
            read_failed: false,
        }
    }
}

pub async fn read_history_core(root: &Path) -> HistoryReadResult {
    let history_path = root.join(HISTORY_FILE_NAME);
    if !history_path.exists() {
        return HistoryReadResult::empty();
    }
    let content = match tokio::fs::read_to_string(&history_path).await {
        Ok(text) => text,
        Err(_) => {
            return HistoryReadResult {
                items: Vec::new(),
                read_failed: true,
            };
        }
    };
    match serde_json::from_str::<Vec<UploadHistoryItem>>(&content) {
        Ok(items) => HistoryReadResult {
            items,
            read_failed: false,
        },
        Err(_) => HistoryReadResult {
            items: Vec::new(),
            read_failed: true,
        },
    }
}

/// Prepends `item`, retains at most [`MAX_HISTORY_ITEMS`], deletes trimmed preview files, and
/// leaves an unreadable existing `upload-history.json` untouched instead of clobbering it.
pub async fn add_history_item(root: &Path, item: UploadHistoryItem) -> Result<bool> {
    let existing = read_history_core(root).await;
    if existing.read_failed {
        return Ok(false);
    }

    let mut items = existing.items;
    items.insert(0, item);
    if items.len() > MAX_HISTORY_ITEMS {
        let removed = items.split_off(MAX_HISTORY_ITEMS);
        for old in removed {
            try_delete_preview(root, &old.local_preview_path).await;
        }
    }

    let json = serde_json::to_string_pretty(&items)?;
    write_file_atomically(&root.join(HISTORY_FILE_NAME), json.as_bytes()).await?;
    Ok(true)
}

async fn try_delete_preview(root: &Path, path: &str) {
    if path.is_empty() {
        return;
    }
    let candidate = Path::new(path);
    let Ok(meta) = tokio::fs::symlink_metadata(candidate).await else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return;
    }
    let history_dir = root.join("history");
    let Ok(canon_dir) = std::fs::canonicalize(&history_dir) else {
        return;
    };
    let Ok(canon_file) = std::fs::canonicalize(candidate) else {
        return;
    };
    if !canon_file.starts_with(&canon_dir) {
        return;
    }
    let _ = tokio::fs::remove_file(&canon_file).await;
}
