use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, bail};

use crate::files::write_atomic;

/// Platform secret store abstraction matching legacy `ISecretStore`.
pub trait SecretStore: Send + Sync + 'static {
    fn read(&self, key: &str) -> anyhow::Result<Option<String>>;
    fn save(&self, key: &str, value: &str) -> anyhow::Result<()>;
    fn delete(&self, key: &str) -> anyhow::Result<()>;
}

/// Local file-backed secret store scoped strictly to `MPT_DATA_ROOT/secrets.json`.
/// On Unix, writes use mode `0600`. Corrupt files are preserved and reported with path.
pub struct FileSecretStore {
    path: PathBuf,
    gate: Mutex<Option<BTreeMap<String, String>>>,
}

impl FileSecretStore {
    pub fn new(data_root: &Path) -> Self {
        Self {
            path: data_root.join("secrets.json"),
            gate: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_locked<'a>(
        &self,
        guard: &'a mut Option<BTreeMap<String, String>>,
    ) -> anyhow::Result<&'a mut BTreeMap<String, String>> {
        if guard.is_none() {
            let map = if self.path.exists() {
                let raw = std::fs::read_to_string(&self.path)
                    .with_context(|| format!("无法读取密钥文件：{}", self.path.display()))?;
                serde_json::from_str::<BTreeMap<String, String>>(&raw).map_err(|_| {
                    anyhow::anyhow!(
                        "密钥文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
                        self.path.display()
                    )
                })?
            } else {
                BTreeMap::new()
            };
            *guard = Some(map);
        }
        Ok(guard.as_mut().unwrap())
    }

    fn persist(&self, map: &BTreeMap<String, String>) -> anyhow::Result<()> {
        let json = serde_json::to_vec_pretty(map)?;
        write_atomic(&self.path, &json)?;
        restrict_permissions(&self.path);
        Ok(())
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        let _ = std::fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

impl SecretStore for FileSecretStore {
    fn read(&self, key: &str) -> anyhow::Result<Option<String>> {
        if key.is_empty() {
            bail!("密钥名称不能为空。");
        }
        let mut guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let map = self.load_locked(&mut guard)?;
        Ok(map.get(key).cloned())
    }

    fn save(&self, key: &str, value: &str) -> anyhow::Result<()> {
        if key.is_empty() {
            bail!("密钥名称不能为空。");
        }
        let mut guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let map = self.load_locked(&mut guard)?;
        let mut next = map.clone();
        next.insert(key.to_string(), value.to_string());
        self.persist(&next)?;
        *map = next;
        Ok(())
    }

    fn delete(&self, key: &str) -> anyhow::Result<()> {
        if key.is_empty() {
            bail!("密钥名称不能为空。");
        }
        let mut guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let map = self.load_locked(&mut guard)?;
        if !map.contains_key(key) {
            return Ok(());
        }
        let mut next = map.clone();
        next.remove(key);
        self.persist(&next)?;
        *map = next;
        Ok(())
    }
}
