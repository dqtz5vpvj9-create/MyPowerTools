//! Settings schema, validation, and atomic JSON persistence for `screenshot`.

use crate::platform::{ScreenshotEnvironment, ScreenshotPlatform, SystemScreenshotEnvironment};
use crate::resolver::{
    FLAMESHOT_EXECUTABLE, SNOW_SHOT_BINARY, SNOW_SHOT_LEGACY_BINARY, is_accepted_executable,
    resolve_kuaika,
};
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

pub fn default_settings_json() -> Value {
    json!({
        "backend": "auto",
        "executablePath": "",
        "launchWithMyPowerTools": true
    })
}

pub fn settings_schema_json() -> Value {
    json!({
        "type": "object",
        "required": ["launchWithMyPowerTools"],
        "properties": {
            "backend": {
                "type": "string",
                "title": "截图程序",
                "enum": ["auto", "snow-shot", "kuaika", "native"],
                "default": "auto",
                "description": "auto：优先使用已有的外部截图程序，否则自动使用内置原生截图；snow-shot：Snow Shot；kuaika：快咔；native：内置原生截图与标注。"
            },
            "executablePath": {
                "type": "string",
                "title": "截图程序路径",
                "description": "留空则自动查找；未找到外部程序时自动使用内置原生截图。快咔可指定可执行文件、macOS .app 或 Linux AppImage。",
                "default": ""
            },
            "launchWithMyPowerTools": {
                "type": "boolean",
                "title": "随 MyPowerTools 启动",
                "description": "启用后，模块启动时拉起截图程序。关闭模块只停止这次由 MyPowerTools 拉起的进程。",
                "default": true
            }
        }
    })
}

pub fn merge_json(base: &Value, patch: &Value) -> Value {
    let mut out = base.as_object().cloned().unwrap_or_default();
    if let Some(patch_obj) = patch.as_object() {
        for (k, v) in patch_obj {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

pub fn read_backend_id(values: &Value) -> String {
    values
        .get("backend")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto")
        .to_string()
}

pub fn read_executable_override(values: &Value) -> Option<String> {
    values
        .get("executablePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub fn read_launch_with_mpt(values: &Value) -> bool {
    values
        .get("launchWithMyPowerTools")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn validate_settings_json(values: &Value, env: &dyn ScreenshotEnvironment) -> Vec<String> {
    let mut messages = Vec::new();
    let backend = read_backend_id(values);
    if !matches!(backend.as_str(), "auto" | "snow-shot" | "kuaika" | "native") {
        messages.push("请选择受支持的截图程序。".to_string());
    }

    let path_str = values
        .get("executablePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !path_str.is_empty() && backend != "native" {
        if backend == "kuaika" {
            let resolved = resolve_kuaika(env, Some(path_str));
            if !resolved.installed {
                messages.push(resolved.install_hint);
            }
        } else {
            let platform = env.platform();
            let clean = path_str.trim_matches('"');
            let p = Path::new(clean);
            if !p.is_absolute() {
                messages.push("截图程序路径必须是绝对路径。".to_string());
            } else {
                let is_app = clean.to_ascii_lowercase().ends_with(".app");
                let app_binary_exists = is_app
                    && (env.file_exists(&p.join("Contents").join("MacOS").join(SNOW_SHOT_BINARY))
                        || env.file_exists(
                            &p.join("Contents")
                                .join("MacOS")
                                .join(SNOW_SHOT_LEGACY_BINARY),
                        ));
                if !env.file_exists(p) && !app_binary_exists {
                    messages.push("设置中的截图程序路径不存在。".to_string());
                } else if !is_accepted_executable(platform, clean) && !is_app {
                    messages.push(if platform == ScreenshotPlatform::Linux {
                        format!("Linux 上的路径必须指向 {FLAMESHOT_EXECUTABLE}。")
                    } else {
                        "路径必须指向 snow_shot 或 snowshot。".to_string()
                    });
                }
            }
        }
    }

    if let Some(obj) = values.as_object()
        && let Some(val) = obj.get("launchWithMyPowerTools")
        && !val.is_boolean()
    {
        messages.push("随 MyPowerTools 启动必须是布尔值。".to_string());
    }

    messages
}

pub fn validate_settings_system(values: &Value) -> Vec<String> {
    let env = SystemScreenshotEnvironment;
    validate_settings_json(values, &env)
}

pub fn read_settings_from_disk(root: &Path) -> (u64, Value) {
    let path = root.join("settings.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (1, default_settings_json());
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return (1, default_settings_json());
    };
    if let Some(values) = parsed.get("values").filter(|v| v.is_object()) {
        let rev = parsed.get("revision").and_then(Value::as_u64).unwrap_or(1);
        (rev, merge_json(&default_settings_json(), values))
    } else if parsed.is_object() {
        (1, merge_json(&default_settings_json(), &parsed))
    } else {
        (1, default_settings_json())
    }
}

pub async fn write_settings_to_disk(root: &Path, revision: u64, values: &Value) -> Result<()> {
    let doc = json!({
        "revision": revision,
        "values": values,
    });
    let bytes = serde_json::to_vec_pretty(&doc)?;
    write_file_atomically(&root.join("settings.json"), &bytes).await
}

pub async fn write_file_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Screenshot data path '{}' has no parent directory.", path.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("create directory '{}'", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("settings.json");
    let tmp = parent.join(format!(".{name}.{}.tmp", Uuid::new_v4().simple()));
    let res = async {
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(&tmp, path).await?;
        Ok::<(), std::io::Error>(())
    }
    .await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    res.with_context(|| format!("atomically write '{}'", path.display()))
}
