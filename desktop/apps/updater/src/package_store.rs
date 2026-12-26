use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, UpdaterError};
use crate::hash::{constant_time_eq_ascii_ignore_case, sha256_file};
use crate::path_guard::{
    is_symlink_entry, normalize_relative_path, resolve_inside_root, validate_package_id,
    validate_safe_removal_target,
};
use crate::time::format_utc_now;
use crate::transaction::{atomic_write_json, copy_dir_recursive};

pub const SIGNATURE_FORMAT: &str = "mpt-signature-v1";
pub const DEFAULT_HASH_MANIFEST_PATH: &str = "shared/package.hashes.json";
pub const DEFAULT_SIGNATURE_PATH: &str = "shared/package.signature.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageHashManifest {
    pub algorithm: String,
    pub files: Vec<PackageHashEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageHashEntry {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PackageSignatureDocument {
    pub format: String,
    pub package_id: String,
    pub version: String,
    pub hash_manifest: String,
    pub hash_manifest_sha256: String,
    pub signature_state: String,
    pub algorithm: String,
    pub key_id: String,
    pub signer: String,
    pub created_at: String,
    #[serde(default)]
    pub future_algorithms: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    pub path: String,
    pub severity: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackageTrustPolicy {
    pub allow_unsigned_local_packages: bool,
    pub require_signature: bool,
}

impl PackageTrustPolicy {
    pub const LOCAL_DEVELOPMENT: Self = Self {
        allow_unsigned_local_packages: true,
        require_signature: false,
    };
    pub const STRICT_SIGNED: Self = Self {
        allow_unsigned_local_packages: false,
        require_signature: true,
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageTrustReport {
    pub package_directory: PathBuf,
    pub package_id: String,
    pub version: String,
    pub policy: String,
    pub state: String,
    pub hash_manifest_path: String,
    pub signature_path: String,
    pub signing_hook: String,
    pub issues: Vec<ValidationIssue>,
}

impl PackageTrustReport {
    pub fn is_trusted(&self) -> bool {
        self.issues.iter().all(|i| i.severity != "error")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageInstallResult {
    pub success: bool,
    pub package_id: String,
    pub target_path: PathBuf,
    pub issues: Vec<ValidationIssue>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPackageManifest {
    id: String,
    version: String,
    #[serde(default)]
    hashes: Option<String>,
    #[serde(default)]
    trust: Option<RawTrustManifest>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTrustManifest {
    #[serde(default)]
    policy: Option<String>,
    #[serde(default)]
    signature: Option<RawSignatureManifest>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSignatureManifest {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    required: bool,
}

fn is_integrity_metadata(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    name == "package.hashes.json" || name == "package.signature.json"
}

fn read_package_metadata(package_dir: &Path) -> Result<RawPackageManifest> {
    let pkg_json = package_dir.join("package.json");
    let mod_json = package_dir.join("module.json");
    let path = if pkg_json.is_file() {
        pkg_json
    } else if mod_json.is_file() {
        mod_json
    } else {
        return Err(UpdaterError::NotFound(pkg_json));
    };
    let bytes = fs::read(&path)?;
    let manifest: RawPackageManifest = serde_json::from_slice(&bytes)?;
    validate_package_id(&manifest.id)?;
    Ok(manifest)
}

fn resolve_hash_path(manifest: &RawPackageManifest) -> String {
    manifest
        .hashes
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.replace('\\', "/"))
        .unwrap_or_else(|| DEFAULT_HASH_MANIFEST_PATH.to_owned())
}

fn resolve_signature_path(manifest: &RawPackageManifest) -> String {
    manifest
        .trust
        .as_ref()
        .and_then(|t| t.signature.as_ref())
        .and_then(|s| s.path.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.replace('\\', "/"))
        .unwrap_or_else(|| DEFAULT_SIGNATURE_PATH.to_owned())
}

fn collect_package_files(
    root: &Path,
    dir: &Path,
    excluded: &BTreeSet<String>,
    out: &mut Vec<PackageHashEntry>,
) -> Result<()> {
    let mut entries = fs::read_dir(dir)?
        .collect::<std::result::Result<Vec<_>, std::io::Error>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if is_symlink_entry(&path) {
            return Err(UpdaterError::UnsafePath(format!(
                "symbolic link inside package directory: '{}'",
                path.display()
            )));
        }
        let rel = normalize_relative_path(
            &path
                .strip_prefix(root)
                .map_err(|_| UpdaterError::UnsafePath(path.display().to_string()))?
                .to_string_lossy(),
        )?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_package_files(root, &path, excluded, out)?;
        } else if meta.is_file() {
            if is_integrity_metadata(&path) || excluded.contains(&rel.to_ascii_lowercase()) {
                continue;
            }
            let (_, sha256) = sha256_file(&path)?;
            out.push(PackageHashEntry { path: rel, sha256 });
        }
    }
    Ok(())
}

/// Computes and writes `shared/package.hashes.json` (or custom relative path).
pub fn write_hash_manifest(
    package_dir: &Path,
    relative_path: Option<&str>,
    extra_metadata: &[&str],
) -> Result<PathBuf> {
    let manifest_rel = normalize_relative_path(relative_path.unwrap_or(DEFAULT_HASH_MANIFEST_PATH))?;
    let manifest_abs = resolve_inside_root(package_dir, &manifest_rel)?;

    let mut excluded = BTreeSet::new();
    excluded.insert(manifest_rel.to_ascii_lowercase());
    for meta in extra_metadata {
        excluded.insert(normalize_relative_path(meta)?.to_ascii_lowercase());
    }

    let mut files = Vec::new();
    collect_package_files(package_dir, package_dir, &excluded, &mut files)?;
    files.sort_by(|a, b| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()));

    let doc = PackageHashManifest {
        algorithm: "sha256".to_owned(),
        files,
    };
    atomic_write_json(&manifest_abs, &doc)?;
    Ok(manifest_abs)
}

/// Verifies every file listed in the hash manifest and flags unlisted files.
pub fn verify_hash_manifest(
    package_dir: &Path,
    relative_path: &str,
    extra_metadata: &[&str],
) -> Vec<ValidationIssue> {
    let manifest_rel = match normalize_relative_path(relative_path) {
        Ok(rel) => rel,
        Err(err) => {
            return vec![ValidationIssue {
                path: relative_path.to_owned(),
                severity: "error".to_owned(),
                message: err.to_string(),
            }];
        }
    };
    let manifest_abs = match resolve_inside_root(package_dir, &manifest_rel) {
        Ok(path) => path,
        Err(err) => {
            return vec![ValidationIssue {
                path: manifest_rel,
                severity: "error".to_owned(),
                message: err.to_string(),
            }];
        }
    };
    if !manifest_abs.is_file() {
        return vec![ValidationIssue {
            path: manifest_abs.display().to_string(),
            severity: "error".to_owned(),
            message: "Hash manifest is missing.".to_owned(),
        }];
    }

    let manifest: PackageHashManifest = match fs::read(&manifest_abs)
        .map_err(UpdaterError::Io)
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(UpdaterError::Json))
    {
        Ok(m) => m,
        Err(err) => {
            return vec![ValidationIssue {
                path: manifest_abs.display().to_string(),
                severity: "error".to_owned(),
                message: format!("Hash manifest could not be read: {err}"),
            }];
        }
    };

    let mut issues = Vec::new();
    if !manifest.algorithm.eq_ignore_ascii_case("sha256") {
        issues.push(ValidationIssue {
            path: manifest_abs.display().to_string(),
            severity: "error".to_owned(),
            message: "Hash manifest algorithm must be sha256.".to_owned(),
        });
    }

    let mut excluded = BTreeSet::new();
    excluded.insert(manifest_rel.to_ascii_lowercase());
    for meta in extra_metadata {
        if let Ok(rel) = normalize_relative_path(meta) {
            excluded.insert(rel.to_ascii_lowercase());
        }
    }

    let mut expected = BTreeSet::new();
    for entry in &manifest.files {
        let rel = match normalize_relative_path(&entry.path) {
            Ok(r) => r,
            Err(err) => {
                issues.push(ValidationIssue {
                    path: entry.path.clone(),
                    severity: "error".to_owned(),
                    message: err.to_string(),
                });
                continue;
            }
        };
        let file_path = match resolve_inside_root(package_dir, &rel) {
            Ok(p) => p,
            Err(err) => {
                issues.push(ValidationIssue {
                    path: rel,
                    severity: "error".to_owned(),
                    message: err.to_string(),
                });
                continue;
            }
        };
        expected.insert(rel.to_ascii_lowercase());
        if !file_path.is_file() {
            issues.push(ValidationIssue {
                path: file_path.display().to_string(),
                severity: "error".to_owned(),
                message: "Hashed file is missing.".to_owned(),
            });
            continue;
        }
        match sha256_file(&file_path) {
            Ok((_, actual)) if constant_time_eq_ascii_ignore_case(&actual, &entry.sha256) => {}
            Ok(_) => issues.push(ValidationIssue {
                path: file_path.display().to_string(),
                severity: "error".to_owned(),
                message: "sha256 mismatch.".to_owned(),
            }),
            Err(err) => issues.push(ValidationIssue {
                path: file_path.display().to_string(),
                severity: "error".to_owned(),
                message: err.to_string(),
            }),
        }
    }

    let mut actual_files = Vec::new();
    if let Err(err) = collect_package_files(package_dir, package_dir, &excluded, &mut actual_files) {
        issues.push(ValidationIssue {
            path: package_dir.display().to_string(),
            severity: "error".to_owned(),
            message: err.to_string(),
        });
    } else {
        for entry in actual_files {
            if !expected.contains(&entry.path.to_ascii_lowercase()) {
                issues.push(ValidationIssue {
                    path: entry.path.clone(),
                    severity: "error".to_owned(),
                    message: format!(
                        "Unlisted file '{}' is not present in the hash manifest.",
                        entry.path
                    ),
                });
            }
        }
    }

    issues
}

/// Writes an `unsigned-local-trust` signature hook matching `PackageTrustVerifier.WriteLocalSignatureHook`.
pub fn write_local_signature_hook(
    package_dir: &Path,
    relative_path: Option<&str>,
    signer: &str,
) -> Result<PathBuf> {
    let manifest = read_package_metadata(package_dir)?;
    let hash_rel = resolve_hash_path(&manifest);
    let sig_rel = relative_path
        .map(normalize_relative_path)
        .transpose()?
        .unwrap_or_else(|| resolve_signature_path(&manifest));
    let sig_abs = resolve_inside_root(package_dir, &sig_rel)?;
    let hash_abs = write_hash_manifest(package_dir, Some(&hash_rel), &[&sig_rel])?;
    let (_, hash_manifest_sha256) = sha256_file(&hash_abs)?;

    let doc = PackageSignatureDocument {
        format: SIGNATURE_FORMAT.to_owned(),
        package_id: manifest.id,
        version: manifest.version,
        hash_manifest: hash_rel,
        hash_manifest_sha256,
        signature_state: "unsigned-local-trust".to_owned(),
        algorithm: "sha256-manifest-local".to_owned(),
        key_id: "local-development".to_owned(),
        signer: signer.to_owned(),
        created_at: format_utc_now(),
        future_algorithms: vec![
            "ed25519-detached".to_owned(),
            "x509-rsa-sha256".to_owned(),
            "sigstore-bundle".to_owned(),
        ],
    };
    atomic_write_json(&sig_abs, &doc)?;
    Ok(sig_abs)
}

/// Verifies a package directory against `policy`, matching `PackageTrustVerifier.Verify`.
pub fn verify_package_trust(
    package_dir: &Path,
    policy: PackageTrustPolicy,
) -> Result<PackageTrustReport> {
    let manifest = read_package_metadata(package_dir)?;
    let hash_rel = resolve_hash_path(&manifest);
    let sig_rel = resolve_signature_path(&manifest);
    let trust_policy = manifest
        .trust
        .as_ref()
        .and_then(|t| t.policy.as_deref())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("local")
        .to_owned();
    let expected_format = manifest
        .trust
        .as_ref()
        .and_then(|t| t.signature.as_ref())
        .and_then(|s| s.format.as_deref())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(SIGNATURE_FORMAT)
        .to_owned();
    let signature_required = policy.require_signature
        || trust_policy.eq_ignore_ascii_case("signed")
        || manifest
            .trust
            .as_ref()
            .and_then(|t| t.signature.as_ref())
            .is_some_and(|s| s.required);

    let sig_abs = match (
        resolve_inside_root(package_dir, &hash_rel),
        resolve_inside_root(package_dir, &sig_rel),
    ) {
        (Ok(_), Ok(sig)) => sig,
        (Err(err), _) | (_, Err(err)) => {
            return Ok(PackageTrustReport {
                package_directory: package_dir.to_path_buf(),
                package_id: manifest.id,
                version: manifest.version,
                policy: trust_policy,
                state: "invalid-trust-manifest".to_owned(),
                hash_manifest_path: hash_rel,
                signature_path: sig_rel,
                signing_hook: "none".to_owned(),
                issues: vec![ValidationIssue {
                    path: package_dir.display().to_string(),
                    severity: "error".to_owned(),
                    message: err.to_string(),
                }],
            });
        }
    };

    let mut issues = verify_hash_manifest(package_dir, &hash_rel, &[&sig_rel]);
    let mut state = "local-trust".to_owned();
    let mut signing_hook = "none".to_owned();

    if sig_abs.is_file() {
        state = "signature-hook".to_owned();
        signing_hook = "present".to_owned();
        match fs::read(&sig_abs)
            .map_err(UpdaterError::Io)
            .and_then(|b| serde_json::from_slice::<PackageSignatureDocument>(&b).map_err(UpdaterError::Json))
        {
            Ok(sig) => {
                if !sig.format.eq_ignore_ascii_case(&expected_format) {
                    issues.push(ValidationIssue {
                        path: sig_abs.display().to_string(),
                        severity: "error".to_owned(),
                        message: format!("Package signature hook format must be {expected_format}."),
                    });
                }
                if !sig.package_id.eq_ignore_ascii_case(&manifest.id) {
                    issues.push(ValidationIssue {
                        path: sig_abs.display().to_string(),
                        severity: "error".to_owned(),
                        message: "Package signature hook package id does not match manifest.".to_owned(),
                    });
                }
                if !sig.version.eq_ignore_ascii_case(&manifest.version) {
                    issues.push(ValidationIssue {
                        path: sig_abs.display().to_string(),
                        severity: "error".to_owned(),
                        message: "Package signature hook version does not match manifest.".to_owned(),
                    });
                }
                if !sig.hash_manifest.replace('\\', "/").eq_ignore_ascii_case(&hash_rel) {
                    issues.push(ValidationIssue {
                        path: sig_abs.display().to_string(),
                        severity: "error".to_owned(),
                        message: "Package signature hook points at a different hash manifest.".to_owned(),
                    });
                }
                if let Ok(hash_abs) = resolve_inside_root(package_dir, &hash_rel)
                    && hash_abs.is_file()
                    && let Ok((_, actual_hash)) = sha256_file(&hash_abs)
                    && !constant_time_eq_ascii_ignore_case(&actual_hash, &sig.hash_manifest_sha256)
                {
                    issues.push(ValidationIssue {
                        path: sig_abs.display().to_string(),
                        severity: "error".to_owned(),
                        message: "Package signature hook hash-manifest sha256 does not match.".to_owned(),
                    });
                }
                if sig.signature_state.trim().is_empty() {
                    issues.push(ValidationIssue {
                        path: sig_abs.display().to_string(),
                        severity: "error".to_owned(),
                        message: "Package signature hook state is missing.".to_owned(),
                    });
                } else if sig.signature_state.eq_ignore_ascii_case("unsigned-local-trust")
                    && (signature_required || !policy.allow_unsigned_local_packages)
                {
                    state = "unsigned-local-trust".to_owned();
                    issues.push(ValidationIssue {
                        path: sig_abs.display().to_string(),
                        severity: "error".to_owned(),
                        message: "Package signature hook is marked 'unsigned-local-trust' and cannot satisfy strict signature policy.".to_owned(),
                    });
                }
            }
            Err(err) => issues.push(ValidationIssue {
                path: sig_abs.display().to_string(),
                severity: "error".to_owned(),
                message: format!("Package signature hook could not be parsed: {err}"),
            }),
        }
    } else if signature_required {
        state = "missing-signature".to_owned();
        issues.push(ValidationIssue {
            path: sig_abs.display().to_string(),
            severity: "error".to_owned(),
            message: "Package signature hook is missing.".to_owned(),
        });
    } else if policy.allow_unsigned_local_packages {
        issues.push(ValidationIssue {
            path: sig_abs.display().to_string(),
            severity: "warning".to_owned(),
            message: "Unsigned local package allowed by local trust policy.".to_owned(),
        });
    } else {
        state = "untrusted".to_owned();
        issues.push(ValidationIssue {
            path: sig_abs.display().to_string(),
            severity: "error".to_owned(),
            message: "Unsigned package is not trusted by the active policy.".to_owned(),
        });
    }

    Ok(PackageTrustReport {
        package_directory: package_dir.to_path_buf(),
        package_id: manifest.id,
        version: manifest.version,
        policy: trust_policy,
        state,
        hash_manifest_path: hash_rel,
        signature_path: sig_rel,
        signing_hook,
        issues,
    })
}

/// Transactional local package store matching legacy `PackageStore.cs`.
pub struct PackageStore {
    store_root: PathBuf,
}

impl PackageStore {
    pub fn new(store_root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&store_root)?;
        Ok(Self { store_root })
    }

    pub fn store_root(&self) -> &Path {
        &self.store_root
    }

    fn resolve_target(&self, package_id: &str) -> Result<(PathBuf, PathBuf)> {
        let safe_id = validate_package_id(package_id)?;
        let target = resolve_inside_root(&self.store_root, &safe_id)?;
        let backup = resolve_inside_root(&self.store_root, &format!("{safe_id}.rollback"))?;
        Ok((target, backup))
    }

    pub fn install(&self, package_dir: &Path, signer: &str) -> Result<PackageInstallResult> {
        let manifest = read_package_metadata(package_dir)?;
        let trust = verify_package_trust(package_dir, PackageTrustPolicy::LOCAL_DEVELOPMENT)?;
        if !trust.is_trusted() {
            return Ok(PackageInstallResult {
                success: false,
                package_id: manifest.id,
                target_path: PathBuf::new(),
                issues: trust.issues,
            });
        }

        let (target, backup) = self.resolve_target(&manifest.id)?;
        if backup.exists() {
            fs::remove_dir_all(&backup)?;
        }
        let had_previous = target.exists();
        if had_previous {
            fs::rename(&target, &backup)?;
        }

        let copy_result = (|| -> Result<()> {
            copy_dir_recursive(package_dir, &target)?;
            write_local_signature_hook(&target, None, signer)?;
            Ok(())
        })();

        match copy_result {
            Ok(()) => {
                if backup.exists() {
                    let _ = fs::remove_dir_all(&backup);
                }
                Ok(PackageInstallResult {
                    success: true,
                    package_id: manifest.id,
                    target_path: target,
                    issues: Vec::new(),
                })
            }
            Err(err) => {
                if target.exists() {
                    let _ = fs::remove_dir_all(&target);
                }
                if had_previous && backup.exists() {
                    let _ = fs::rename(&backup, &target);
                }
                Ok(PackageInstallResult {
                    success: false,
                    package_id: manifest.id.clone(),
                    target_path: target,
                    issues: vec![ValidationIssue {
                        path: manifest.id,
                        severity: "error".to_owned(),
                        message: err.to_string(),
                    }],
                })
            }
        }
    }

    pub fn uninstall(
        &self,
        package_id: &str,
        declared_data_roots: &[PathBuf],
        purge_data: bool,
        protected_roots: &[PathBuf],
    ) -> Result<PackageInstallResult> {
        let (target, backup) = self.resolve_target(package_id)?;
        if !target.exists() {
            return Ok(PackageInstallResult {
                success: false,
                package_id: package_id.to_owned(),
                target_path: target.clone(),
                issues: vec![ValidationIssue {
                    path: target.display().to_string(),
                    severity: "error".to_owned(),
                    message: "Package is not installed.".to_owned(),
                }],
            });
        }
        if backup.exists() {
            fs::remove_dir_all(&backup)?;
        }
        fs::rename(&target, &backup)?;

        let mut issues = Vec::new();
        if purge_data {
            for data_root in declared_data_roots {
                let leaf = data_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match validate_safe_removal_target(data_root, &leaf, protected_roots, true) {
                    Ok(safe) => {
                        if safe.exists()
                            && let Err(err) = fs::remove_dir_all(&safe)
                        {
                            issues.push(ValidationIssue {
                                path: safe.display().to_string(),
                                severity: "error".to_owned(),
                                message: err.to_string(),
                            });
                        }
                    }
                    Err(err) => issues.push(ValidationIssue {
                        path: data_root.display().to_string(),
                        severity: "error".to_owned(),
                        message: err.to_string(),
                    }),
                }
            }
        }

        Ok(PackageInstallResult {
            success: issues.is_empty(),
            package_id: package_id.to_owned(),
            target_path: backup,
            issues,
        })
    }

    pub fn rollback(&self, package_id: &str) -> Result<PackageInstallResult> {
        let (target, backup) = self.resolve_target(package_id)?;
        if !backup.exists() {
            return Ok(PackageInstallResult {
                success: false,
                package_id: package_id.to_owned(),
                target_path: target,
                issues: vec![ValidationIssue {
                    path: backup.display().to_string(),
                    severity: "error".to_owned(),
                    message: "Rollback package does not exist.".to_owned(),
                }],
            });
        }
        if target.exists() {
            fs::remove_dir_all(&target)?;
        }
        fs::rename(&backup, &target)?;
        Ok(PackageInstallResult {
            success: true,
            package_id: package_id.to_owned(),
            target_path: target,
            issues: Vec::new(),
        })
    }

    pub fn repair(&self, package_id: &str) -> Result<Vec<ValidationIssue>> {
        let (target, _) = self.resolve_target(package_id)?;
        if !target.exists() {
            return Ok(vec![ValidationIssue {
                path: target.display().to_string(),
                severity: "error".to_owned(),
                message: "Package is not installed.".to_owned(),
            }]);
        }
        let report = verify_package_trust(&target, PackageTrustPolicy::LOCAL_DEVELOPMENT)?;
        Ok(report.issues)
    }
}
