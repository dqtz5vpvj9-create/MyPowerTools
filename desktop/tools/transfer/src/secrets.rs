//! Unified OS credential vault adapter shared by `mpt-file-transfer` and `mpt-transfer-cloud`.
//!
//! Uses `mpt_transfer_cloud::OsSecretStore` (Windows Credential Manager with chunking, macOS
//! Keychain Services, Linux libsecret `secret-tool`) with NO plaintext file fallback. Tests inject
//! [`MemorySecretStore`] via [`crate::TransferOverrides`].

use std::path::Path;
use std::sync::Arc;

use mpt_transfer_cloud::secrets::{MODULE_ID, MemorySecretStore, OsSecretStore, SecretStore as CloudSecretStore};

/// Bridges `mpt_transfer_cloud::SecretStore` into `mpt_file_transfer::SecretStore` under the
/// shared `"file-transfer"` module namespace so both crates read and write the exact same vault.
pub struct CloudSecretAdapter {
    inner: Arc<dyn CloudSecretStore>,
}

impl CloudSecretAdapter {
    pub fn new(inner: Arc<dyn CloudSecretStore>) -> Self {
        Self { inner }
    }

    pub fn inner(&self) -> &Arc<dyn CloudSecretStore> {
        &self.inner
    }
}

impl mpt_file_transfer::SecretStore for CloudSecretAdapter {
    fn read(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.inner.read(MODULE_ID, key)
    }

    fn save(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.inner.save(MODULE_ID, key, value)
    }

    fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.inner.delete(MODULE_ID, key)
    }
}

/// Returns the platform OS credential vault scoped to `data_dir`.
///
/// Fails explicitly on platforms lacking a secure vault; never creates plaintext `secrets.json`.
pub fn default_secret_store(data_dir: &Path) -> Arc<dyn CloudSecretStore> {
    Arc::new(OsSecretStore::for_root(data_dir))
}

/// Convenience helper constructing an isolated in-memory secret store for tests.
pub fn memory_secret_store() -> Arc<MemorySecretStore> {
    MemorySecretStore::new()
}
