use std::path::Path;

use anyhow::bail;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_BATCH_FILES: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchItemResult {
    pub path: String,
    pub name: String,
    pub ok: bool,
    pub cancelled: bool,
    pub message: String,
}

pub fn display_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
        .to_string()
}

pub fn parse_paths(args: &Value) -> anyhow::Result<Vec<String>> {
    let raw = args
        .get("paths")
        .filter(|v| !v.is_null())
        .or_else(|| args.get("path").filter(|v| !v.is_null()));
    let Some(value) = raw else {
        return Ok(Vec::new());
    };

    let mut paths = Vec::new();
    match value {
        Value::Array(arr) => {
            for item in arr {
                if item.is_null() {
                    continue;
                }
                let s = item
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("请选择文件；路径必须是字符串。"))?;
                if !s.trim().is_empty() {
                    paths.push(s.to_string());
                }
            }
        }
        Value::String(s) => {
            if !s.is_empty() {
                paths.push(s.clone());
            }
        }
        _ => bail!("请选择文件；路径必须是绝对路径。"),
    }

    if paths.len() > MAX_BATCH_FILES {
        bail!("一次最多发送 {MAX_BATCH_FILES} 个文件。");
    }
    for path in &paths {
        if !Path::new(path).is_absolute() {
            bail!("请选择文件；路径必须是绝对路径。");
        }
    }
    Ok(paths)
}

pub fn summary(results: &[BatchItemResult]) -> String {
    let done = results.iter().filter(|item| item.ok).count();
    let cancelled = results.iter().filter(|item| item.cancelled).count();
    let failed: Vec<&BatchItemResult> = results
        .iter()
        .filter(|item| !item.ok && !item.cancelled)
        .collect();
    let mut text = format!("共 {} 个文件，成功 {done} 个", results.len());
    if cancelled > 0 {
        text.push_str(&format!("，已取消 {cancelled} 个"));
    }
    if !failed.is_empty() {
        let preview = failed
            .iter()
            .take(3)
            .map(|item| format!("{}（{}）", item.name, item.message))
            .collect::<Vec<_>>()
            .join("；");
        text.push_str(&format!("，失败 {} 个：{preview}", failed.len()));
        if failed.len() > 3 {
            text.push_str(" 等");
        }
    }
    text.push('。');
    text
}
