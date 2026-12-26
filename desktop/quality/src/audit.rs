//! Release artifact auditor verifying official Rust binaries (including `mpt-capture`),
//! platform-specific Windows/macOS package layouts, allowlisted Rust sidecars,
//! PE/Mach-O/ELF headers, forbidden .NET/legacy/debug artifacts, symlink confinement,
//! XML `Info.plist` identities, and optional SHA-256 manifests.

use crate::json::{JsonObj, JsonValue};
use crate::model::{
    ALLOWLISTED_RUST_SIDECARS, MACOS_INSTALLER_REQUIRED_BINARIES, MACOS_REQUIRED_BINARIES,
    OFFICIAL_BINARIES, Platform, WINDOWS_REQUIRED_BINARIES, canonical_binary_name,
};
use crate::sha256::sha256_file_hex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_SCAN_CHUNK: usize = 256 * 1024;
const MAX_PLIST_DEPTH: usize = 64;

/// Packaging layout profile validated by `audit_release`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseLayout {
    /// Infer layout from `AuditOptions::platform` and bundle metadata (`Contents/Info.plist`).
    Auto,
    /// Windows flat-root executable layout (`desktop/packaging/windows/layout-spec.json`).
    WindowsFlat,
    /// macOS `MyPowerTools.app` bundle layout (`desktop/packaging/macos/build-bundle.sh`).
    MacOsApp,
    /// macOS `MyPowerTools Installer.app` bundle layout (`desktop/packaging/macos/build-installer-bundle.sh`).
    MacOsInstaller,
    /// Generic inventory layout (Linux/other or custom `--expected-binary` layouts).
    Generic,
}

impl ReleaseLayout {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "windows-flat" | "windows_flat" | "windows" => Some(Self::WindowsFlat),
            "macos-app" | "macos_app" | "macos" => Some(Self::MacOsApp),
            "macos-installer" | "macos_installer" | "installer-mac" => Some(Self::MacOsInstaller),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::WindowsFlat => "windows-flat",
            Self::MacOsApp => "macos-app",
            Self::MacOsInstaller => "macos-installer",
            Self::Generic => "generic",
        }
    }

    /// Default required binary list for this layout.
    pub fn default_required_binaries(self) -> &'static [&'static str] {
        match self {
            Self::WindowsFlat => WINDOWS_REQUIRED_BINARIES,
            Self::MacOsApp => MACOS_REQUIRED_BINARIES,
            Self::MacOsInstaller => MACOS_INSTALLER_REQUIRED_BINARIES,
            Self::Auto | Self::Generic => OFFICIAL_BINARIES,
        }
    }

    fn is_macos_bundle(self) -> bool {
        matches!(self, Self::MacOsApp | Self::MacOsInstaller)
    }

    fn is_strict_layout(self) -> bool {
        matches!(
            self,
            Self::WindowsFlat | Self::MacOsApp | Self::MacOsInstaller
        )
    }
}

struct HelperBundleSpec {
    bundle_name: &'static str,
    bundle_id: &'static str,
    executable: &'static str,
    require_lsui_element: bool,
    require_background_only: bool,
    required: bool,
}

const MACOS_HELPERS: &[HelperBundleSpec] = &[
    HelperBundleSpec {
        bundle_name: "MyPowerTools Runner.app",
        bundle_id: "com.mypowertools.runner",
        executable: "mpt-core",
        require_lsui_element: true,
        require_background_only: false,
        required: true,
    },
    HelperBundleSpec {
        bundle_name: "MyPowerTools Web.app",
        bundle_id: "com.mypowertools.web",
        executable: "mpt-web",
        require_lsui_element: true,
        require_background_only: false,
        required: true,
    },
    HelperBundleSpec {
        bundle_name: "MyPowerTools Shell.app",
        bundle_id: "com.mypowertools.shell",
        executable: "MyPowerTools",
        require_lsui_element: true,
        require_background_only: false,
        required: false,
    },
    HelperBundleSpec {
        bundle_name: "MyPowerTools ServiceManager.app",
        bundle_id: "com.mypowertools.servicemanager",
        executable: "mpt-core",
        require_lsui_element: false,
        require_background_only: true,
        required: false,
    },
    HelperBundleSpec {
        bundle_name: "MyPowerTools Remote Notifications.app",
        bundle_id: "com.mypowertools.remote-notifications",
        executable: "mpt-core",
        require_lsui_element: true,
        require_background_only: false,
        required: false,
    },
];

/// Severity of a release audit finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AuditSeverity {
    Error,
    Warning,
}

impl AuditSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// Individual finding from release auditing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditFinding {
    pub severity: AuditSeverity,
    pub code: String,
    pub path: String,
    pub message: String,
}

impl AuditFinding {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert(
                "severity",
                JsonValue::String(self.severity.as_str().to_owned()),
            )
            .insert("code", JsonValue::String(self.code.clone()))
            .insert("path", JsonValue::String(self.path.clone()))
            .insert("message", JsonValue::String(self.message.clone()))
            .build()
    }
}

/// Parsed executable format metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryHeaderInfo {
    pub format: String,
    pub arch: String,
    pub subsystem: Option<String>,
    pub has_clr_header: bool,
}

/// Inventory entry for one discovered official binary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryAuditEntry {
    pub name: String,
    pub relative_path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub header: Option<BinaryHeaderInfo>,
}

impl BinaryAuditEntry {
    pub fn to_json(&self) -> JsonValue {
        let header_json = match &self.header {
            Some(h) => JsonObj::new()
                .insert("format", JsonValue::String(h.format.clone()))
                .insert("arch", JsonValue::String(h.arch.clone()))
                .insert("subsystem", JsonValue::from_opt_str(h.subsystem.as_deref()))
                .insert("has_clr_header", JsonValue::Bool(h.has_clr_header))
                .build(),
            None => JsonValue::Null,
        };
        JsonObj::new()
            .insert("name", JsonValue::String(self.name.clone()))
            .insert(
                "relative_path",
                JsonValue::String(self.relative_path.clone()),
            )
            .insert("size_bytes", JsonValue::from_u64(self.size_bytes))
            .insert("sha256", JsonValue::String(self.sha256.clone()))
            .insert("header", header_json)
            .build()
    }
}

/// Options controlling `audit_release`.
#[derive(Clone, Debug)]
pub struct AuditOptions {
    pub platform: Platform,
    pub layout: ReleaseLayout,
    /// When empty, defaults to the resolved layout's required binary inventory.
    pub expected_binaries: Vec<String>,
    pub manifest_path: Option<PathBuf>,
    /// Third-party non-MPT artifacts explicitly exempted from forbidden/unexpected checks.
    pub allowed_third_party: BTreeSet<String>,
    /// Additional allowlisted Rust sidecars (bare name or relative path).
    /// Unlike `allowed_third_party`, allowlisted Rust sidecars are STILL audited
    /// for .NET artifacts, CLR headers, runtime markers, and platform binary format.
    pub allowed_rust_sidecars: BTreeSet<String>,
    /// Optional `X.Y.Z` version expected in macOS `Contents/Info.plist`.
    pub expected_version: Option<String>,
    pub strict: bool,
    pub max_total_bytes: Option<u64>,
}

impl AuditOptions {
    pub fn for_platform(platform: Platform) -> Self {
        Self {
            platform,
            ..Self::default()
        }
    }

    pub fn for_layout(layout: ReleaseLayout) -> Self {
        let platform = match layout {
            ReleaseLayout::WindowsFlat => Platform::Windows,
            ReleaseLayout::MacOsApp | ReleaseLayout::MacOsInstaller => Platform::MacOs,
            ReleaseLayout::Auto | ReleaseLayout::Generic => Platform::current(),
        };
        Self {
            platform,
            layout,
            ..Self::default()
        }
    }
}

impl Default for AuditOptions {
    fn default() -> Self {
        Self {
            platform: Platform::current(),
            layout: ReleaseLayout::Auto,
            expected_binaries: Vec::new(),
            manifest_path: None,
            allowed_third_party: BTreeSet::new(),
            allowed_rust_sidecars: BTreeSet::new(),
            expected_version: None,
            strict: false,
            max_total_bytes: None,
        }
    }
}

/// Complete release audit report.
#[derive(Clone, Debug)]
pub struct ReleaseAuditReport {
    pub release_dir: String,
    pub platform: Platform,
    pub layout: ReleaseLayout,
    pub total_files: usize,
    pub total_bytes: u64,
    pub category_bytes: BTreeMap<String, u64>,
    pub binaries: Vec<BinaryAuditEntry>,
    pub allowlisted_sidecars: Vec<BinaryAuditEntry>,
    pub missing_binaries: Vec<String>,
    pub findings: Vec<AuditFinding>,
    pub dotnet_clean: bool,
    pub passed: bool,
}

impl ReleaseAuditReport {
    pub fn to_json(&self) -> JsonValue {
        let mut cat_obj = JsonObj::new();
        for (k, v) in &self.category_bytes {
            cat_obj = cat_obj.insert(k.clone(), JsonValue::from_u64(*v));
        }
        JsonObj::new()
            .insert("schema_version", JsonValue::from_u64(1))
            .insert("mode", JsonValue::String("audit-release".to_owned()))
            .insert("release_dir", JsonValue::String(self.release_dir.clone()))
            .insert(
                "platform",
                JsonValue::String(self.platform.as_str().to_owned()),
            )
            .insert("layout", JsonValue::String(self.layout.as_str().to_owned()))
            .insert("total_files", JsonValue::from_usize(self.total_files))
            .insert("total_bytes", JsonValue::from_u64(self.total_bytes))
            .insert("category_bytes", cat_obj.build())
            .insert(
                "binaries",
                JsonValue::Array(self.binaries.iter().map(BinaryAuditEntry::to_json).collect()),
            )
            .insert(
                "allowlisted_sidecars",
                JsonValue::Array(
                    self.allowlisted_sidecars
                        .iter()
                        .map(BinaryAuditEntry::to_json)
                        .collect(),
                ),
            )
            .insert(
                "missing_binaries",
                JsonValue::Array(
                    self.missing_binaries
                        .iter()
                        .map(|s| JsonValue::String(s.clone()))
                        .collect(),
                ),
            )
            .insert(
                "findings",
                JsonValue::Array(self.findings.iter().map(AuditFinding::to_json).collect()),
            )
            .insert("dotnet_clean", JsonValue::Bool(self.dotnet_clean))
            .insert("passed", JsonValue::Bool(self.passed))
            .build()
    }
}

const FORBIDDEN_EXACT_NAMES: &[(&str, &str)] = &[
    ("coreclr.dll", "dotnet_runtime"),
    ("hostfxr.dll", "dotnet_runtime"),
    ("hostpolicy.dll", "dotnet_runtime"),
    ("clrjit.dll", "dotnet_runtime"),
    ("mscordaccore.dll", "dotnet_runtime"),
    ("mscordbi.dll", "dotnet_runtime"),
    ("mscorlib.dll", "dotnet_runtime"),
    ("mscoree.dll", "dotnet_runtime"),
    ("libcoreclr.dylib", "dotnet_runtime"),
    ("libhostfxr.dylib", "dotnet_runtime"),
    ("libhostpolicy.dylib", "dotnet_runtime"),
    ("libclrjit.dylib", "dotnet_runtime"),
    ("libmscordaccore.dylib", "dotnet_runtime"),
    ("libmscordbi.dylib", "dotnet_runtime"),
    ("libcoreclr.so", "dotnet_runtime"),
    ("libhostfxr.so", "dotnet_runtime"),
    ("libhostpolicy.so", "dotnet_runtime"),
    ("libclrjit.so", "dotnet_runtime"),
    ("dotnet.exe", "dotnet_runtime"),
    ("dotnet", "dotnet_runtime"),
    ("dotnet-runtime", "dotnet_runtime"),
    ("createdump.exe", "dotnet_runtime"),
    ("createdump", "dotnet_runtime"),
    ("newtonsoft.json.dll", "dotnet_assembly"),
    ("google.protobuf.dll", "dotnet_assembly"),
    ("libskiasharp.dll", "legacy_native_ui"),
    ("libskiasharp.dylib", "legacy_native_ui"),
    ("libskiasharp.so", "legacy_native_ui"),
    ("libharfbuzzsharp.dll", "legacy_native_ui"),
    ("libharfbuzzsharp.dylib", "legacy_native_ui"),
    ("libharfbuzzsharp.so", "legacy_native_ui"),
    ("mptandroidtools.runtime", "legacy_dotnet_host"),
    ("mptandroidtools.runtime.exe", "legacy_dotnet_host"),
    ("mptandroidtools.runtime.dll", "legacy_dotnet_host"),
    ("mptstandalonehost", "legacy_dotnet_host"),
    ("mptstandalonehost.exe", "legacy_dotnet_host"),
    ("mptstandalonehost.dll", "legacy_dotnet_host"),
    ("remotenotifications.service", "legacy_dotnet_host"),
    ("remotenotifications.service.exe", "legacy_dotnet_host"),
    ("remotenotifications.service.dll", "legacy_dotnet_host"),
    ("mypowertools.shell.avalonia", "legacy_dotnet_host"),
    ("mypowertools.runner", "legacy_dotnet_host"),
    ("mypowertools.servicemanager", "legacy_dotnet_host"),
    ("mypowertools.cli", "legacy_dotnet_host"),
    ("mypowertools.elevatedbroker", "legacy_dotnet_host"),
    ("dev-update.manifest.json", "dev_leftover"),
    ("node.exe", "unapproved_runtime"),
    ("python.exe", "unapproved_runtime"),
    ("jvm.dll", "unapproved_runtime"),
    ("libjvm.dylib", "unapproved_runtime"),
    ("libjvm.so", "unapproved_runtime"),
    ("ucrtbased.dll", "debug_crt"),
];

const FORBIDDEN_DIR_SEGMENTS: &[&str] = &[
    "shared/microsoft.netcore.app",
    "shared/microsoft.aspnetcore.app",
    "shared/microsoft.windowsdesktop.app",
    "runtime/dotnet",
    "runtimes/dotnet",
    "host/fxr",
];

const WINDOWS_ONLY_BINARIES: &[&str] = &["mpt-broker", "mpt-remap"];

const FORBIDDEN_PREFIXES: &[(&str, &str)] = &[
    ("system.", "dotnet_assembly"),
    ("microsoft.netcore.", "dotnet_runtime"),
    ("microsoft.aspnetcore.", "dotnet_runtime"),
    ("microsoft.extensions.", "dotnet_assembly"),
    ("avalonia.", "legacy_avalonia"),
    ("mypowertools.", "legacy_dotnet_host"),
    ("grpc.", "dotnet_assembly"),
    ("xunit.", "test_leftover"),
    ("libmono", "unapproved_runtime"),
    ("mono-2.0", "unapproved_runtime"),
    ("libcef", "unapproved_runtime"),
    ("python3", "unapproved_runtime"),
    ("libnode", "unapproved_runtime"),
];

const FORBIDDEN_SUFFIXES: &[(&str, &str)] = &[
    (".runtimeconfig.json", "dotnet_metadata"),
    (".deps.json", "dotnet_metadata"),
    (".exe.config", "dotnet_metadata"),
    (".nupkg", "dotnet_metadata"),
    (".assets.json", "dotnet_metadata"),
    ("tests.dll", "test_leftover"),
    (".ilk", "debug_leftover"),
    (".exp", "debug_leftover"),
    (".iobj", "debug_leftover"),
    (".ipdb", "debug_leftover"),
    ("_d.dll", "debug_crt"),
];

const FORBIDDEN_BINARY_MARKERS: &[(&str, &str)] = &[
    ("coreclr_initialize", "dotnet_runtime_marker"),
    ("hostfxr_initialize_for_runtime_config", "dotnet_runtime_marker"),
    ("DOTNET_BUNDLE_EXTRACT_BASE_DIR", "dotnet_singlefile_marker"),
    ("Microsoft.NETCore.App", "dotnet_runtime_marker"),
    ("Microsoft.AspNetCore.App", "dotnet_runtime_marker"),
    ("_CorExeMain", "dotnet_clr_entry"),
    ("_CorDllMain", "dotnet_clr_entry"),
    ("mscoree.dll", "dotnet_clr_import"),
    ("Avalonia.Base", "legacy_avalonia_marker"),
    ("DOTNET_ROLL_FORWARD", "dotnet_bootstrap_marker"),
];

/// Audits a release directory strictly and deterministically.
pub fn audit_release(
    release_dir: &Path,
    options: &AuditOptions,
) -> Result<ReleaseAuditReport, String> {
    if !release_dir.is_dir() {
        return Err(format!(
            "release directory does not exist: {}",
            release_dir.display()
        ));
    }
    if let Some(ref version) = options.expected_version {
        if !is_valid_version_triplet(version) {
            return Err(format!(
                "expected_version '{version}' must match X.Y.Z"
            ));
        }
    }
    let root_canon = fs::canonicalize(release_dir)
        .map_err(|e| format!("failed to canonicalize '{}': {e}", release_dir.display()))?;
    let layout = resolve_layout(&root_canon, options);

    let mut files = Vec::new();
    let mut findings = Vec::new();
    collect_files(&root_canon, &root_canon, &mut files, &mut findings)?;
    files.sort();

    let effective_expected: Vec<String> = if options.expected_binaries.is_empty() {
        layout
            .default_required_binaries()
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        options.expected_binaries.clone()
    };

    let mut expected_map: BTreeMap<String, String> = BTreeMap::new();
    let mut expected_paths: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut expected_rel_by_key: BTreeMap<String, String> = BTreeMap::new();
    for raw_name in &effective_expected {
        let canonical = canonical_binary_name(raw_name);
        let key = canonical.to_ascii_lowercase();
        let display = canonical.clone();
        let rel = expected_binary_rel_path(layout, &canonical);
        expected_map.insert(key.clone(), display.clone());
        let lookup_key = if layout == ReleaseLayout::WindowsFlat {
            rel.to_ascii_lowercase()
        } else {
            rel.clone()
        };
        expected_paths.insert(lookup_key, (key.clone(), display));
        expected_rel_by_key.insert(key, rel);
    }

    let sidecar_paths = build_allowlisted_sidecar_paths(
        layout,
        &expected_map,
        &options.allowed_rust_sidecars,
        &mut findings,
    );
    let optional_helper_paths: BTreeSet<String> = if layout == ReleaseLayout::MacOsApp {
        MACOS_HELPERS
            .iter()
            .filter(|h| !h.required)
            .map(|h| {
                format!(
                    "Contents/MacOS/Helpers/{}/Contents/MacOS/{}",
                    h.bundle_name, h.executable
                )
            })
            .collect()
    } else {
        BTreeSet::new()
    };

    let mut found_binaries: BTreeMap<String, BinaryAuditEntry> = BTreeMap::new();
    let mut found_sidecars: BTreeMap<String, BinaryAuditEntry> = BTreeMap::new();
    let mut category_bytes: BTreeMap<String, u64> = BTreeMap::new();
    let mut total_bytes = 0u64;

    for (rel_path, full_path) in &files {
        let meta = match fs::symlink_metadata(full_path) {
            Ok(m) => m,
            Err(e) => {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "stat_failed".to_owned(),
                    path: rel_path.clone(),
                    message: format!("cannot stat file: {e}"),
                });
                continue;
            }
        };
        let size = meta.len();
        total_bytes = total_bytes.saturating_add(size);

        let file_name = full_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let lower_name = file_name.to_ascii_lowercase();
        let lower_rel = rel_path.to_ascii_lowercase();
        let allowed_tp = options.allowed_third_party.contains(&lower_name)
            || options.allowed_third_party.contains(&lower_rel);

        let role = classify_file_role(
            rel_path,
            &file_name,
            layout,
            &expected_paths,
            &expected_rel_by_key,
            &expected_map,
            &sidecar_paths,
            &optional_helper_paths,
        );

        let category = categorize_release_file(&lower_name, &lower_rel, &role);
        *category_bytes.entry(category.to_owned()).or_insert(0) += size;

        // Check forbidden .NET path segments.
        if !allowed_tp && is_forbidden_dotnet_path(&lower_rel) {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "dotnet_runtime_dir".to_owned(),
                path: rel_path.clone(),
                message: "release contains a bundled .NET runtime directory".to_owned(),
            });
        }

        // Check forbidden filenames, prefixes, suffixes, and macOS forbidden extensions.
        if !allowed_tp {
            let permit_shell_prefix = is_expected_windows_rust_shell(layout, rel_path, &role);
            check_filename_rules(
                &lower_name,
                rel_path,
                layout,
                options.strict,
                permit_shell_prefix,
                &mut findings,
            );
        }

        let is_tracked_role = matches!(
            role,
            BinaryRole::ExpectedPrimary { .. }
                | BinaryRole::AllowlistedSidecar { .. }
                | BinaryRole::OptionalMacHelper
        );
        let is_binary_candidate = is_tracked_role
            || !matches!(role, BinaryRole::Other)
            || lower_name.ends_with(".exe")
            || lower_name.ends_with(".dll")
            || lower_name.ends_with(".dylib")
            || lower_name.ends_with(".so")
            || has_executable_magic(full_path);

        let header = if is_binary_candidate {
            match inspect_binary_header(full_path) {
                Ok(h) => h,
                Err(e) => {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Warning,
                        code: "header_read_failed".to_owned(),
                        path: rel_path.clone(),
                        message: format!("failed to inspect binary header: {e}"),
                    });
                    None
                }
            }
        } else {
            None
        };

        if let Some(ref h) = header {
            if h.has_clr_header && !allowed_tp {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "dotnet_clr_header".to_owned(),
                    path: rel_path.clone(),
                    message:
                        "PE binary contains a non-empty CLR runtime header (managed .NET assembly)"
                            .to_owned(),
                });
            }
            if let BinaryRole::ExpectedPrimary { ref key, .. } = role {
                if key == "mypowertools"
                    && h.format == "pe"
                    && h.subsystem.as_deref() != Some("windows_gui")
                {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Error,
                        code: "shell_console_subsystem".to_owned(),
                        path: rel_path.clone(),
                        message: format!(
                            "GUI shell binary MyPowerTools.exe must use WINDOWS_GUI subsystem (found {:?})",
                            h.subsystem
                        ),
                    });
                }
            }
        }

        if is_binary_candidate && !allowed_tp {
            scan_binary_markers(full_path, rel_path, &mut findings);
        }

        match role {
            BinaryRole::ExpectedPrimary { key, display_name } => {
                validate_tracked_binary(
                    rel_path,
                    &file_name,
                    size,
                    &meta,
                    layout,
                    header.as_ref(),
                    &mut findings,
                );
                let sha256 = sha256_file_hex(full_path)
                    .map_err(|e| format!("failed to hash '{}': {e}", full_path.display()))?;
                if let Some(prev) = found_binaries.get(&key) {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Warning,
                        code: "duplicate_official_binary".to_owned(),
                        path: rel_path.clone(),
                        message: format!(
                            "duplicate copy of official binary '{display_name}' (already seen at '{}')",
                            prev.relative_path
                        ),
                    });
                } else {
                    found_binaries.insert(
                        key,
                        BinaryAuditEntry {
                            name: display_name,
                            relative_path: rel_path.clone(),
                            size_bytes: size,
                            sha256,
                            header,
                        },
                    );
                }
            }
            BinaryRole::AllowlistedSidecar { key, display_name } => {
                validate_tracked_binary(
                    rel_path,
                    &file_name,
                    size,
                    &meta,
                    layout,
                    header.as_ref(),
                    &mut findings,
                );
                let sha256 = sha256_file_hex(full_path)
                    .map_err(|e| format!("failed to hash '{}': {e}", full_path.display()))?;
                let entry = BinaryAuditEntry {
                    name: display_name,
                    relative_path: rel_path.clone(),
                    size_bytes: size,
                    sha256,
                    header,
                };
                found_binaries
                    .entry(key.clone())
                    .or_insert_with(|| entry.clone());
                found_sidecars.entry(key).or_insert(entry);
            }
            BinaryRole::OptionalMacHelper => {
                validate_tracked_binary(
                    rel_path,
                    &file_name,
                    size,
                    &meta,
                    layout,
                    header.as_ref(),
                    &mut findings,
                );
            }
            BinaryRole::MisplacedOfficial { expected_path } => {
                if !allowed_tp {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Error,
                        code: "wrong_binary_layout".to_owned(),
                        path: rel_path.clone(),
                        message: format!(
                            "binary '{file_name}' is not at expected {} layout path '{expected_path}'",
                            layout.as_str()
                        ),
                    });
                }
            }
            BinaryRole::WrongPlatformBinary => {
                if !allowed_tp {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Error,
                        code: "unexpected_binary".to_owned(),
                        path: rel_path.clone(),
                        message: format!(
                            "Windows-only binary '{file_name}' is not permitted in {} layout",
                            layout.as_str()
                        ),
                    });
                }
            }
            BinaryRole::Other => {
                if layout.is_strict_layout() && is_binary_candidate && !allowed_tp {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Error,
                        code: "unexpected_binary".to_owned(),
                        path: rel_path.clone(),
                        message: format!(
                            "unallowlisted binary '{file_name}' is not permitted in {} layout",
                            layout.as_str()
                        ),
                    });
                }
            }
        }
    }

    // Validate macOS bundle structure, Info.plist identities, and payload directories.
    match layout {
        ReleaseLayout::MacOsApp => {
            validate_macos_app_bundle(&root_canon, options.expected_version.as_deref(), &mut findings);
        }
        ReleaseLayout::MacOsInstaller => {
            validate_macos_installer_bundle(
                &root_canon,
                options.expected_version.as_deref(),
                &mut findings,
            );
        }
        ReleaseLayout::Auto | ReleaseLayout::WindowsFlat | ReleaseLayout::Generic => {}
    }

    let mut missing_binaries = Vec::new();
    for (key, display_name) in &expected_map {
        if !found_binaries.contains_key(key) {
            missing_binaries.push(display_name.clone());
            let missing_path = expected_rel_by_key
                .get(key)
                .cloned()
                .unwrap_or_else(|| display_name.clone());
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "missing_official_binary".to_owned(),
                path: missing_path,
                message: format!(
                    "required official Rust binary '{display_name}' is missing for {} layout",
                    layout.as_str()
                ),
            });
        }
    }

    if options
        .max_total_bytes
        .is_some_and(|max_bytes| total_bytes > max_bytes)
    {
        let max_bytes = options.max_total_bytes.unwrap_or(0);
        findings.push(AuditFinding {
            severity: AuditSeverity::Error,
            code: "release_size_budget_exceeded".to_owned(),
            path: ".".to_owned(),
            message: format!(
                "release total size {total_bytes} bytes exceeds limit {max_bytes} bytes"
            ),
        });
    }

    if let Some(ref manifest_path) = options.manifest_path {
        verify_sha256_manifest(&root_canon, manifest_path, &mut findings);
    }

    let dotnet_clean = !findings.iter().any(|f| {
        f.severity == AuditSeverity::Error
            && (f.code.starts_with("dotnet_")
                || f.code.starts_with("legacy_avalonia")
                || f.code == "legacy_dotnet_host")
    });
    let has_errors = findings.iter().any(|f| f.severity == AuditSeverity::Error);

    let passed = !has_errors && missing_binaries.is_empty();
    Ok(ReleaseAuditReport {
        release_dir: release_dir.display().to_string(),
        platform: options.platform,
        layout,
        total_files: files.len(),
        total_bytes,
        category_bytes,
        binaries: found_binaries.into_values().collect(),
        allowlisted_sidecars: found_sidecars.into_values().collect(),
        missing_binaries,
        findings,
        dotnet_clean,
        passed,
    })
}

enum BinaryRole {
    ExpectedPrimary { key: String, display_name: String },
    AllowlistedSidecar { key: String, display_name: String },
    OptionalMacHelper,
    MisplacedOfficial { expected_path: String },
    WrongPlatformBinary,
    Other,
}

fn resolve_layout(root_canon: &Path, options: &AuditOptions) -> ReleaseLayout {
    match options.layout {
        ReleaseLayout::Auto => match options.platform {
            Platform::Windows => ReleaseLayout::WindowsFlat,
            Platform::MacOs => {
                let info_path = root_canon.join("Contents").join("Info.plist");
                if let Ok(plist) = parse_xml_plist_file(&info_path) {
                    if plist.get_string("CFBundleIdentifier") == Some("com.mypowertools.installer")
                    {
                        return ReleaseLayout::MacOsInstaller;
                    }
                }
                ReleaseLayout::MacOsApp
            }
            Platform::Linux | Platform::Other => ReleaseLayout::Generic,
        },
        explicit => explicit,
    }
}

fn expected_binary_rel_path(layout: ReleaseLayout, canonical: &str) -> String {
    match layout {
        ReleaseLayout::WindowsFlat => format!("{canonical}.exe"),
        ReleaseLayout::MacOsApp => match canonical.to_ascii_lowercase().as_str() {
            "mypowertools" => "Contents/MacOS/MyPowerTools".to_owned(),
            "mpt" => "Contents/MacOS/Cli/mpt".to_owned(),
            "mpt-updater" => "Contents/MacOS/Cli/mpt-updater".to_owned(),
            "mpt-transfer-mcp" => "Contents/MacOS/Cli/mpt-transfer-mcp".to_owned(),
            "mpt-capture" => "Contents/MacOS/Cli/mpt-capture".to_owned(),
            "mpt-core" => {
                "Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/mpt-core".to_owned()
            }
            "mpt-web" => {
                "Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/MacOS/mpt-web".to_owned()
            }
            _ => format!("Contents/MacOS/Cli/{canonical}"),
        },
        ReleaseLayout::MacOsInstaller => match canonical.to_ascii_lowercase().as_str() {
            "mpt-installer-mac" => "Contents/MacOS/mpt-installer-mac".to_owned(),
            "mpt-updater" => "Contents/MacOS/mpt-updater".to_owned(),
            _ => format!("Contents/MacOS/{canonical}"),
        },
        ReleaseLayout::Auto | ReleaseLayout::Generic => canonical.to_owned(),
    }
}

fn normalize_sidecar_spec(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    replaced
        .strip_prefix("./")
        .unwrap_or(&replaced)
        .to_owned()
}

fn build_allowlisted_sidecar_paths(
    layout: ReleaseLayout,
    expected_map: &BTreeMap<String, String>,
    caller_sidecars: &BTreeSet<String>,
    findings: &mut Vec<AuditFinding>,
) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    let mut insert_sidecar = |rel: String, display: String| {
        let key = canonical_binary_name(&display).to_ascii_lowercase();
        if expected_map.contains_key(&key) {
            return;
        }
        let lookup = if layout == ReleaseLayout::WindowsFlat {
            rel.to_ascii_lowercase()
        } else {
            rel
        };
        out.insert(lookup, (key, display));
    };

    if matches!(
        layout,
        ReleaseLayout::WindowsFlat | ReleaseLayout::MacOsApp | ReleaseLayout::Generic
    ) {
        for &sidecar in ALLOWLISTED_RUST_SIDECARS {
            let rel = expected_binary_rel_path(layout, sidecar);
            insert_sidecar(rel, sidecar.to_owned());
        }
    }

    for raw in caller_sidecars {
        let spec = normalize_sidecar_spec(raw);
        if spec.is_empty() {
            continue;
        }
        if spec.contains('/') {
            if !is_safe_relative_path(&spec) {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "invalid_sidecar_allowlist".to_owned(),
                    path: spec,
                    message: "allowlisted Rust sidecar path must be a safe relative path".to_owned(),
                });
                continue;
            }
            let file_name = spec.rsplit('/').next().unwrap_or(&spec);
            let display = canonical_binary_name(file_name);
            insert_sidecar(spec, display);
        } else {
            let display = canonical_binary_name(&spec);
            let rel = expected_binary_rel_path(layout, &display);
            insert_sidecar(rel, display);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn classify_file_role(
    rel_path: &str,
    file_name: &str,
    layout: ReleaseLayout,
    expected_paths: &BTreeMap<String, (String, String)>,
    expected_rel_by_key: &BTreeMap<String, String>,
    expected_map: &BTreeMap<String, String>,
    sidecar_paths: &BTreeMap<String, (String, String)>,
    optional_helper_paths: &BTreeSet<String>,
) -> BinaryRole {
    let canonical = canonical_binary_name(file_name);
    let canonical_lower = canonical.to_ascii_lowercase();

    if layout == ReleaseLayout::Generic {
        if let Some(display_name) = expected_map.get(&canonical_lower) {
            return BinaryRole::ExpectedPrimary {
                key: canonical_lower,
                display_name: display_name.clone(),
            };
        }
        if sidecar_paths
            .values()
            .any(|(k, _)| k == &canonical_lower)
        {
            return BinaryRole::AllowlistedSidecar {
                key: canonical_lower,
                display_name: canonical,
            };
        }
        return BinaryRole::Other;
    }

    let lookup = if layout == ReleaseLayout::WindowsFlat {
        rel_path.to_ascii_lowercase()
    } else {
        rel_path.to_owned()
    };

    if let Some((key, display_name)) = expected_paths.get(&lookup) {
        return BinaryRole::ExpectedPrimary {
            key: key.clone(),
            display_name: display_name.clone(),
        };
    }
    if let Some((key, display_name)) = sidecar_paths.get(&lookup) {
        return BinaryRole::AllowlistedSidecar {
            key: key.clone(),
            display_name: display_name.clone(),
        };
    }
    if layout == ReleaseLayout::MacOsApp && optional_helper_paths.contains(rel_path) {
        return BinaryRole::OptionalMacHelper;
    }
    if layout.is_macos_bundle()
        && WINDOWS_ONLY_BINARIES
            .iter()
            .any(|w| w.eq_ignore_ascii_case(&canonical_lower))
    {
        return BinaryRole::WrongPlatformBinary;
    }
    if let Some(expected_path) = expected_rel_by_key.get(&canonical_lower) {
        return BinaryRole::MisplacedOfficial {
            expected_path: expected_path.clone(),
        };
    }
    if matches!(layout, ReleaseLayout::WindowsFlat | ReleaseLayout::MacOsApp)
        && ALLOWLISTED_RUST_SIDECARS
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&canonical_lower))
    {
        return BinaryRole::MisplacedOfficial {
            expected_path: expected_binary_rel_path(layout, &canonical),
        };
    }
    if layout == ReleaseLayout::MacOsApp
        && OFFICIAL_BINARIES
            .iter()
            .any(|b| b.eq_ignore_ascii_case(&canonical_lower))
    {
        return BinaryRole::MisplacedOfficial {
            expected_path: expected_binary_rel_path(layout, &canonical),
        };
    }
    BinaryRole::Other
}

fn validate_tracked_binary(
    rel_path: &str,
    file_name: &str,
    size: u64,
    _meta: &fs::Metadata,
    layout: ReleaseLayout,
    header: Option<&BinaryHeaderInfo>,
    findings: &mut Vec<AuditFinding>,
) {
    if size == 0 {
        findings.push(AuditFinding {
            severity: AuditSeverity::Error,
            code: "empty_binary".to_owned(),
            path: rel_path.to_owned(),
            message: format!("official binary '{file_name}' is 0 bytes"),
        });
    }
    match layout {
        ReleaseLayout::WindowsFlat => {
            if header.map(|h| h.format.as_str()) != Some("pe") {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "invalid_binary_format".to_owned(),
                    path: rel_path.to_owned(),
                    message: format!(
                        "Windows binary '{file_name}' must be a PE executable (found {:?})",
                        header.map(|h| h.format.as_str())
                    ),
                });
            }
        }
        ReleaseLayout::MacOsApp | ReleaseLayout::MacOsInstaller => {
            let valid_macho = matches!(
                header.map(|h| h.format.as_str()),
                Some("macho_64" | "macho_32" | "macho_universal")
            );
            if !valid_macho {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "invalid_binary_format".to_owned(),
                    path: rel_path.to_owned(),
                    message: format!(
                        "macOS binary '{file_name}' must be a Mach-O executable (found {:?})",
                        header.map(|h| h.format.as_str())
                    ),
                });
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if _meta.permissions().mode() & 0o111 == 0 {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Error,
                        code: "missing_exec_bit".to_owned(),
                        path: rel_path.to_owned(),
                        message: format!("macOS binary '{rel_path}' lacks execute permission"),
                    });
                }
            }
        }
        ReleaseLayout::Auto | ReleaseLayout::Generic => {}
    }
}

fn is_forbidden_dotnet_path(lower_rel: &str) -> bool {
    if lower_rel == "runtime" || lower_rel.starts_with("runtime/") {
        return true;
    }
    if lower_rel.split('/').any(|seg| seg == "dotnet-runtime") {
        return true;
    }
    FORBIDDEN_DIR_SEGMENTS.iter().any(|needle| {
        lower_rel == *needle
            || lower_rel.starts_with(&format!("{needle}/"))
            || lower_rel.contains(&format!("/{needle}/"))
            || lower_rel.ends_with(&format!("/{needle}"))
    })
}

fn collect_files(
    root_canon: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
    findings: &mut Vec<AuditFinding>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory '{}': {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir entry error: {e}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("symlink_metadata '{}' failed: {e}", path.display()))?;
        let rel = path
            .strip_prefix(root_canon)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");

        if meta.file_type().is_symlink() {
            match fs::canonicalize(&path) {
                Ok(target) if target.starts_with(root_canon) => {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Warning,
                        code: "internal_symlink".to_owned(),
                        path: rel,
                        message: "release contains a symlink within the release root".to_owned(),
                    });
                }
                Ok(_) => {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Error,
                        code: "symlink_escape".to_owned(),
                        path: rel,
                        message: "symlink resolves outside the release root".to_owned(),
                    });
                }
                Err(e) => {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Error,
                        code: "broken_symlink".to_owned(),
                        path: rel,
                        message: format!("broken symlink target: {e}"),
                    });
                }
            }
            continue;
        }

        if meta.is_dir() {
            let lower_rel = rel.to_ascii_lowercase();
            if is_forbidden_dotnet_path(&lower_rel) {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "dotnet_runtime_dir".to_owned(),
                    path: rel,
                    message: "release contains a forbidden .NET runtime directory".to_owned(),
                });
            }
            collect_files(root_canon, &path, out, findings)?;
        } else if meta.is_file() {
            out.push((rel, path));
        }
    }
    Ok(())
}

fn categorize_release_file(lower_name: &str, lower_rel: &str, role: &BinaryRole) -> &'static str {
    if matches!(role, BinaryRole::ExpectedPrimary { .. }) {
        return "official_binary";
    }
    if matches!(
        role,
        BinaryRole::AllowlistedSidecar { .. } | BinaryRole::OptionalMacHelper
    ) {
        return "rust_sidecar";
    }
    if lower_name.ends_with(".dll")
        || lower_name.ends_with(".dylib")
        || lower_name.ends_with(".so")
    {
        return "native_library";
    }
    if lower_name.ends_with(".pdb")
        || lower_name.ends_with(".dsym")
        || lower_rel.contains(".dsym/")
    {
        return "debug_symbols";
    }
    if lower_name.ends_with(".json")
        || lower_name.ends_with(".toml")
        || lower_name.ends_with(".plist")
    {
        return "metadata";
    }
    "assets_other"
}

fn is_expected_windows_rust_shell(
    layout: ReleaseLayout,
    rel_path: &str,
    role: &BinaryRole,
) -> bool {
    layout == ReleaseLayout::WindowsFlat
        && rel_path == "MyPowerTools.exe"
        && matches!(role, BinaryRole::ExpectedPrimary { key, .. } if key == "mypowertools")
}

fn check_filename_rules(
    lower_name: &str,
    rel_path: &str,
    layout: ReleaseLayout,
    strict: bool,
    permit_expected_shell_prefix: bool,
    findings: &mut Vec<AuditFinding>,
) {
    for &(exact, code) in FORBIDDEN_EXACT_NAMES {
        if lower_name == exact {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: code.to_owned(),
                path: rel_path.to_owned(),
                message: format!("forbidden artifact '{lower_name}' detected ({code})"),
            });
            return;
        }
    }
    let is_code_like = lower_name.ends_with(".dll")
        || lower_name.ends_with(".exe")
        || lower_name.ends_with(".so")
        || lower_name.ends_with(".dylib")
        || !lower_name.contains('.');
    if is_code_like {
        for &(prefix, code) in FORBIDDEN_PREFIXES {
            if prefix == "mypowertools." && permit_expected_shell_prefix {
                continue;
            }
            if lower_name.starts_with(prefix) {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: code.to_owned(),
                    path: rel_path.to_owned(),
                    message: format!("forbidden prefix '{prefix}' detected ({code})"),
                });
                return;
            }
        }
    }
    for &(suffix, code) in FORBIDDEN_SUFFIXES {
        if lower_name.ends_with(suffix) {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: code.to_owned(),
                path: rel_path.to_owned(),
                message: format!("forbidden suffix '{suffix}' detected ({code})"),
            });
            return;
        }
    }
    if layout.is_macos_bundle() && lower_name.ends_with(".dll") {
        findings.push(AuditFinding {
            severity: AuditSeverity::Error,
            code: "dotnet_assembly".to_owned(),
            path: rel_path.to_owned(),
            message: "legacy .NET/Windows .dll file is forbidden in macOS bundle".to_owned(),
        });
        return;
    }
    if lower_name.ends_with(".pdb") {
        findings.push(AuditFinding {
            severity: if strict || layout.is_macos_bundle() {
                AuditSeverity::Error
            } else {
                AuditSeverity::Warning
            },
            code: "debug_pdb".to_owned(),
            path: rel_path.to_owned(),
            message: "debug symbol file (.pdb) present in release directory".to_owned(),
        });
    }
}

fn has_executable_magic(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut head = [0u8; 4];
    if f.read(&mut head).unwrap_or(0) < 4 {
        return false;
    }
    matches!(
        head,
        [b'M', b'Z', _, _]
            | [0x7f, b'E', b'L', b'F']
            | [0xcf, 0xfa, 0xed, 0xfe]
            | [0xfe, 0xed, 0xfa, 0xcf]
            | [0xce, 0xfa, 0xed, 0xfe]
            | [0xfe, 0xed, 0xfa, 0xce]
            | [0xca, 0xfe, 0xba, 0xbe]
    )
}

/// Parses PE32/PE32+ (including CLR DataDirectory[14] and subsystem), Mach-O, and ELF headers.
pub fn inspect_binary_header(path: &Path) -> Result<Option<BinaryHeaderInfo>, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 4096];
    let n = file.read(&mut buf).map_err(|e| e.to_string())?;
    let head = &buf[..n];
    if head.len() < 4 {
        return Ok(None);
    }

    if &head[0..2] == b"MZ" && head.len() >= 0x40 {
        let pe_offset = read_u32_le(head, 0x3c) as usize;
        if let Some(info) = parse_pe_at(&mut file, pe_offset)? {
            return Ok(Some(info));
        }
        return Ok(None);
    }

    if &head[0..4] == b"\x7fELF" && head.len() >= 20 {
        let arch = match read_u16_le(head, 18) {
            0x3e => "x86_64",
            0xb7 => "aarch64",
            0x03 => "x86",
            _ => "unknown",
        };
        return Ok(Some(BinaryHeaderInfo {
            format: "elf".to_owned(),
            arch: arch.to_owned(),
            subsystem: None,
            has_clr_header: false,
        }));
    }

    let magic_be = read_u32_be(head, 0);
    if magic_be == 0xcafe_babe && head.len() >= 8 {
        let nfat = read_u32_be(head, 4);
        if (1..=16).contains(&nfat) {
            return Ok(Some(BinaryHeaderInfo {
                format: "macho_universal".to_owned(),
                arch: "universal".to_owned(),
                subsystem: None,
                has_clr_header: false,
            }));
        }
    }

    let magic_le = read_u32_le(head, 0);
    if matches!(magic_le, 0xfeed_facf | 0xfeed_face) && head.len() >= 8 {
        let arch = match read_u32_le(head, 4) {
            0x0100_0007 => "x86_64",
            0x0100_000c => "aarch64",
            0x0000_0007 => "x86",
            _ => "unknown",
        };
        return Ok(Some(BinaryHeaderInfo {
            format: if magic_le == 0xfeed_facf {
                "macho_64".to_owned()
            } else {
                "macho_32".to_owned()
            },
            arch: arch.to_owned(),
            subsystem: None,
            has_clr_header: false,
        }));
    }

    Ok(None)
}

fn parse_pe_at(file: &mut File, pe_offset: usize) -> Result<Option<BinaryHeaderInfo>, String> {
    use std::io::{Seek, SeekFrom};
    if file.seek(SeekFrom::Start(pe_offset as u64)).is_err() {
        return Ok(None);
    }
    let mut header = [0u8; 256];
    let read = file.read(&mut header).map_err(|e| e.to_string())?;
    let h = &header[..read];
    if h.len() < 24 || &h[0..4] != b"PE\0\0" {
        return Ok(None);
    }
    let machine = read_u16_le(h, 4);
    let size_of_opt = read_u16_le(h, 20) as usize;
    let arch = match machine {
        0x8664 => "x86_64",
        0xaa64 => "aarch64",
        0x014c => "x86",
        _ => "unknown",
    };

    let opt = 24usize;
    if size_of_opt < 2 || h.len() < opt + 2 {
        return Ok(Some(BinaryHeaderInfo {
            format: "pe".to_owned(),
            arch: arch.to_owned(),
            subsystem: None,
            has_clr_header: false,
        }));
    }
    let opt_magic = read_u16_le(h, opt);
    let subsystem = if size_of_opt >= 70 && h.len() >= opt + 70 {
        match read_u16_le(h, opt + 68) {
            2 => Some("windows_gui".to_owned()),
            3 => Some("windows_cui".to_owned()),
            other => Some(format!("subsystem_{other}")),
        }
    } else {
        None
    };

    // DataDirectory[14] is IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR (CLR runtime header).
    let (num_rva_off, dd_base_off) = match opt_magic {
        0x010b => (92usize, 96usize),  // PE32
        0x020b => (108usize, 112usize), // PE32+
        _ => {
            return Ok(Some(BinaryHeaderInfo {
                format: "pe".to_owned(),
                arch: arch.to_owned(),
                subsystem,
                has_clr_header: false,
            }));
        }
    };

    let mut has_clr = false;
    let clr_off = dd_base_off + 14 * 8;
    if size_of_opt >= clr_off + 8 && h.len() >= opt + clr_off + 8 {
        let num_dirs = read_u32_le(h, opt + num_rva_off);
        if num_dirs > 14 {
            let clr_rva = read_u32_le(h, opt + clr_off);
            let clr_size = read_u32_le(h, opt + clr_off + 4);
            has_clr = clr_rva != 0 || clr_size != 0;
        }
    }

    Ok(Some(BinaryHeaderInfo {
        format: "pe".to_owned(),
        arch: arch.to_owned(),
        subsystem,
        has_clr_header: has_clr,
    }))
}

fn scan_binary_markers(full_path: &Path, rel_path: &str, findings: &mut Vec<AuditFinding>) {
    let Ok(mut file) = File::open(full_path) else {
        return;
    };
    let overlap = FORBIDDEN_BINARY_MARKERS
        .iter()
        .map(|(m, _)| m.len() * 2)
        .max()
        .unwrap_or(64);
    let mut buf = vec![0u8; MAX_SCAN_CHUNK];
    let mut carry = Vec::new();
    let mut seen = BTreeSet::new();
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        let mut window = Vec::with_capacity(carry.len() + n);
        window.extend_from_slice(&carry);
        window.extend_from_slice(&buf[..n]);

        for &(marker, code) in FORBIDDEN_BINARY_MARKERS {
            if seen.contains(marker) {
                continue;
            }
            if contains_ascii_or_utf16le(&window, marker.as_bytes()) {
                seen.insert(marker);
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: code.to_owned(),
                    path: rel_path.to_owned(),
                    message: format!("binary contains forbidden marker '{marker}'"),
                });
            }
        }

        if window.len() > overlap {
            carry = window[window.len() - overlap..].to_vec();
        } else {
            carry = window;
        }
    }
}

fn contains_ascii_or_utf16le(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() >= needle.len() && haystack.windows(needle.len()).any(|w| w == needle) {
        return true;
    }
    let utf16_len = needle.len() * 2;
    if haystack.len() < utf16_len {
        return false;
    }
    let mut i = 0;
    while i + utf16_len <= haystack.len() {
        let mut matched = true;
        for (k, &b) in needle.iter().enumerate() {
            if haystack[i + k * 2] != b || haystack[i + k * 2 + 1] != 0 {
                matched = false;
                break;
            }
        }
        if matched {
            return true;
        }
        i += 1;
    }
    false
}

fn verify_sha256_manifest(
    root_canon: &Path,
    manifest_path: &Path,
    findings: &mut Vec<AuditFinding>,
) {
    let text = match fs::read_to_string(manifest_path) {
        Ok(t) => t,
        Err(e) => {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "manifest_read_failed".to_owned(),
                path: manifest_path.display().to_string(),
                message: format!("failed to read SHA-256 manifest: {e}"),
            });
            return;
        }
    };
    let json = match JsonValue::parse(&text) {
        Ok(j) => j,
        Err(e) => {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "manifest_parse_failed".to_owned(),
                path: manifest_path.display().to_string(),
                message: format!("invalid JSON in SHA-256 manifest: {e}"),
            });
            return;
        }
    };
    if let Some(alg) = json
        .get("algorithm")
        .or_else(|| json.get("Algorithm"))
        .and_then(JsonValue::as_str)
        .filter(|a| !a.eq_ignore_ascii_case("sha256"))
    {
        findings.push(AuditFinding {
            severity: AuditSeverity::Error,
            code: "manifest_unsupported_algorithm".to_owned(),
            path: manifest_path.display().to_string(),
            message: format!("unsupported hash algorithm '{alg}', expected 'sha256'"),
        });
        return;
    }
    let Some(entries) = json
        .get("files")
        .or_else(|| json.get("Files"))
        .and_then(JsonValue::as_array)
    else {
        findings.push(AuditFinding {
            severity: AuditSeverity::Error,
            code: "manifest_missing_files".to_owned(),
            path: manifest_path.display().to_string(),
            message: "SHA-256 manifest is missing 'files' array".to_owned(),
        });
        return;
    };

    for entry in entries {
        let Some(rel) = entry
            .get("path")
            .or_else(|| entry.get("Path"))
            .and_then(JsonValue::as_str)
        else {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "manifest_invalid_entry".to_owned(),
                path: manifest_path.display().to_string(),
                message: "manifest entry missing 'path'".to_owned(),
            });
            continue;
        };
        let Some(expected_hash) = entry
            .get("sha256")
            .or_else(|| entry.get("Sha256"))
            .and_then(JsonValue::as_str)
        else {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "manifest_invalid_entry".to_owned(),
                path: rel.to_owned(),
                message: "manifest entry missing 'sha256'".to_owned(),
            });
            continue;
        };
        if !is_safe_relative_path(rel) {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "manifest_path_escape".to_owned(),
                path: rel.to_owned(),
                message: "manifest path escapes release root or is absolute".to_owned(),
            });
            continue;
        }
        let target = root_canon.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "manifest_symlink_rejected".to_owned(),
                    path: rel.to_owned(),
                    message: "manifest entry must not be a symbolic link".to_owned(),
                });
                continue;
            }
            Ok(_) => {}
            Err(_) => {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "manifest_file_missing".to_owned(),
                    path: rel.to_owned(),
                    message: "file referenced by manifest is missing".to_owned(),
                });
                continue;
            }
        }
        let Ok(canon_target) = fs::canonicalize(&target) else {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "manifest_file_missing".to_owned(),
                path: rel.to_owned(),
                message: "failed to canonicalize manifest target".to_owned(),
            });
            continue;
        };
        if !canon_target.starts_with(root_canon) {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "manifest_path_escape".to_owned(),
                path: rel.to_owned(),
                message: "canonical manifest target escapes release root".to_owned(),
            });
            continue;
        }
        match sha256_file_hex(&canon_target) {
            Ok(actual) if actual.eq_ignore_ascii_case(expected_hash.trim()) => {}
            Ok(actual) => {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "manifest_hash_mismatch".to_owned(),
                    path: rel.to_owned(),
                    message: format!("SHA-256 mismatch: expected {expected_hash}, got {actual}"),
                });
            }
            Err(e) => {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "manifest_hash_error".to_owned(),
                    path: rel.to_owned(),
                    message: format!("failed to compute SHA-256: {e}"),
                });
            }
        }
    }
}

/// Checks whether `raw` matches `X.Y.Z` with numeric segments.
pub fn is_valid_version_triplet(raw: &str) -> bool {
    let mut parts = raw.split('.');
    let Some(a) = parts.next() else {
        return false;
    };
    let Some(b) = parts.next() else {
        return false;
    };
    let Some(c) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && [a, b, c]
            .iter()
            .all(|seg| !seg.is_empty() && seg.bytes().all(|ch| ch.is_ascii_digit()))
}

fn min_macos_version_ok(raw: Option<&str>) -> bool {
    let Some(ver) = raw.map(str::trim) else {
        return false;
    };
    let parts: Vec<&str> = ver.split('.').collect();
    if !(parts.len() == 2 || parts.len() == 3) {
        return false;
    }
    if !parts
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|ch| ch.is_ascii_digit()))
    {
        return false;
    }
    parts[0].parse::<u32>().is_ok_and(|major| major >= 13)
}

fn validate_macos_app_bundle(
    root_canon: &Path,
    expected_version: Option<&str>,
    findings: &mut Vec<AuditFinding>,
) {
    for rel_dir in ["Contents/MacOS/modules", "Contents/MacOS/ServiceUnits"] {
        let candidate = root_canon.join(rel_dir.replace('/', std::path::MAIN_SEPARATOR_STR));
        if !candidate.is_dir() {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "missing_bundle_dir".to_owned(),
                path: rel_dir.to_owned(),
                message: format!("required macOS bundle directory '{rel_dir}' is missing"),
            });
        }
    }
    let runner_hosted = root_canon
        .join("Contents")
        .join("MacOS")
        .join("ServiceUnits")
        .join("runner-hosted");
    if !runner_hosted.is_file() {
        findings.push(AuditFinding {
            severity: AuditSeverity::Warning,
            code: "runner_hosted_marker_missing".to_owned(),
            path: "Contents/MacOS/ServiceUnits/runner-hosted".to_owned(),
            message: "ServiceUnits/runner-hosted marker is absent".to_owned(),
        });
    }

    let info_rel = "Contents/Info.plist";
    let info_path = root_canon.join("Contents").join("Info.plist");
    if let Some(plist) = load_and_check_plist_common(&info_path, info_rel, expected_version, findings)
    {
        if plist.get_string("CFBundleIdentifier") != Some("com.mypowertools.desktop") {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "plist_bundle_id_mismatch".to_owned(),
                path: info_rel.to_owned(),
                message: format!(
                    "outer MyPowerTools.app CFBundleIdentifier must be 'com.mypowertools.desktop' (found {:?})",
                    plist.get_string("CFBundleIdentifier")
                ),
            });
        }
        if plist.get_string("CFBundleExecutable") != Some("MyPowerTools") {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "plist_executable_mismatch".to_owned(),
                path: info_rel.to_owned(),
                message: format!(
                    "outer MyPowerTools.app CFBundleExecutable must be 'MyPowerTools' (found {:?})",
                    plist.get_string("CFBundleExecutable")
                ),
            });
        }
        if plist.get_bool("LSUIElement") != Some(true) {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "plist_lsui_element_required".to_owned(),
                path: info_rel.to_owned(),
                message: "outer MyPowerTools.app must set LSUIElement=true".to_owned(),
            });
        }
        if !plist.has_url_scheme("mypowertools") {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "plist_url_scheme_missing".to_owned(),
                path: info_rel.to_owned(),
                message: "outer MyPowerTools.app must declare URL scheme 'mypowertools'".to_owned(),
            });
        }
    }

    for helper in MACOS_HELPERS {
        let helper_rel = format!("Contents/MacOS/Helpers/{}", helper.bundle_name);
        let helper_dir = root_canon.join(helper_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        match fs::symlink_metadata(&helper_dir) {
            Ok(meta) if meta.file_type().is_symlink() => continue,
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "missing_helper_bundle".to_owned(),
                    path: helper_rel,
                    message: format!(
                        "macOS helper '{}' exists but is not a directory bundle",
                        helper.bundle_name
                    ),
                });
                continue;
            }
            Err(_) => {
                if helper.required {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Error,
                        code: "missing_helper_bundle".to_owned(),
                        path: helper_rel,
                        message: format!(
                            "required macOS helper bundle '{}' is missing",
                            helper.bundle_name
                        ),
                    });
                }
                continue;
            }
        }

        let helper_plist_rel = format!("{helper_rel}/Contents/Info.plist");
        let helper_plist_path = helper_dir.join("Contents").join("Info.plist");
        if let Some(plist) =
            load_and_check_plist_common(&helper_plist_path, &helper_plist_rel, None, findings)
        {
            if plist.get_string("CFBundleIdentifier") != Some(helper.bundle_id) {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "plist_bundle_id_mismatch".to_owned(),
                    path: helper_plist_rel.clone(),
                    message: format!(
                        "helper '{}' CFBundleIdentifier must be '{}' (found {:?})",
                        helper.bundle_name,
                        helper.bundle_id,
                        plist.get_string("CFBundleIdentifier")
                    ),
                });
            }
            if plist.get_string("CFBundleExecutable") != Some(helper.executable) {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "plist_executable_mismatch".to_owned(),
                    path: helper_plist_rel.clone(),
                    message: format!(
                        "helper '{}' CFBundleExecutable must be '{}' (found {:?})",
                        helper.bundle_name,
                        helper.executable,
                        plist.get_string("CFBundleExecutable")
                    ),
                });
            }
            if helper.require_lsui_element && plist.get_bool("LSUIElement") != Some(true) {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "plist_lsui_element_required".to_owned(),
                    path: helper_plist_rel.clone(),
                    message: format!(
                        "helper '{}' must set LSUIElement=true",
                        helper.bundle_name
                    ),
                });
            }
            if helper.require_background_only && plist.get_bool("LSBackgroundOnly") != Some(true) {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "plist_background_only_required".to_owned(),
                    path: helper_plist_rel.clone(),
                    message: format!(
                        "helper '{}' must set LSBackgroundOnly=true",
                        helper.bundle_name
                    ),
                });
            }
            if plist.contains_key("CFBundleURLTypes") {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "plist_forbidden_url_types".to_owned(),
                    path: helper_plist_rel,
                    message: format!(
                        "helper '{}' must not declare CFBundleURLTypes",
                        helper.bundle_name
                    ),
                });
            }
        }

        if !helper.required {
            let exe_rel = format!("{helper_rel}/Contents/MacOS/{}", helper.executable);
            let exe_path = helper_dir
                .join("Contents")
                .join("MacOS")
                .join(helper.executable);
            if !exe_path.is_file() {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Error,
                    code: "missing_helper_executable".to_owned(),
                    path: exe_rel,
                    message: format!(
                        "optional helper '{}' is missing executable '{}'",
                        helper.bundle_name, helper.executable
                    ),
                });
            }
        }
    }
}

fn validate_macos_installer_bundle(
    root_canon: &Path,
    expected_version: Option<&str>,
    findings: &mut Vec<AuditFinding>,
) {
    let info_rel = "Contents/Info.plist";
    let info_path = root_canon.join("Contents").join("Info.plist");
    if let Some(plist) = load_and_check_plist_common(&info_path, info_rel, expected_version, findings)
    {
        if plist.get_string("CFBundleIdentifier") != Some("com.mypowertools.installer") {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "plist_bundle_id_mismatch".to_owned(),
                path: info_rel.to_owned(),
                message: format!(
                    "installer CFBundleIdentifier must be 'com.mypowertools.installer' (found {:?})",
                    plist.get_string("CFBundleIdentifier")
                ),
            });
        }
        if plist.get_string("CFBundleExecutable") != Some("mpt-installer-mac") {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "plist_executable_mismatch".to_owned(),
                path: info_rel.to_owned(),
                message: format!(
                    "installer CFBundleExecutable must be 'mpt-installer-mac' (found {:?})",
                    plist.get_string("CFBundleExecutable")
                ),
            });
        }
    }
}

fn load_and_check_plist_common(
    path: &Path,
    rel_path: &str,
    expected_version: Option<&str>,
    findings: &mut Vec<AuditFinding>,
) -> Option<XmlPlist> {
    if !path.is_file() {
        findings.push(AuditFinding {
            severity: AuditSeverity::Error,
            code: "plist_missing".to_owned(),
            path: rel_path.to_owned(),
            message: format!("required macOS Info.plist is missing: {rel_path}"),
        });
        return None;
    }
    let plist = match parse_xml_plist_file(path) {
        Ok(p) => p,
        Err(msg) => {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "plist_parse_failed".to_owned(),
                path: rel_path.to_owned(),
                message: msg,
            });
            return None;
        }
    };
    let min_os = plist.get_string("LSMinimumSystemVersion");
    if !min_macos_version_ok(min_os) {
        findings.push(AuditFinding {
            severity: AuditSeverity::Error,
            code: "plist_min_os_too_low".to_owned(),
            path: rel_path.to_owned(),
            message: format!(
                "LSMinimumSystemVersion must be >= 13.0 (found {:?})",
                min_os
            ),
        });
    }
    let version = plist.get_string("CFBundleShortVersionString");
    match version {
        Some(v) if is_valid_version_triplet(v) => {
            if let Some(expected) = expected_version {
                if v != expected {
                    findings.push(AuditFinding {
                        severity: AuditSeverity::Error,
                        code: "plist_version_mismatch".to_owned(),
                        path: rel_path.to_owned(),
                        message: format!(
                            "CFBundleShortVersionString mismatch: bundle='{v}', expected='{expected}'"
                        ),
                    });
                }
            }
        }
        other => {
            findings.push(AuditFinding {
                severity: AuditSeverity::Error,
                code: "plist_invalid_version".to_owned(),
                path: rel_path.to_owned(),
                message: format!(
                    "CFBundleShortVersionString must match X.Y.Z (found {:?})",
                    other
                ),
            });
        }
    }
    Some(plist)
}

#[derive(Clone, Debug)]
enum PlistValue {
    String(String),
    Bool(bool),
    Array(Vec<PlistValue>),
    Dict(BTreeMap<String, PlistValue>),
    Other,
}

#[derive(Clone, Debug)]
struct XmlPlist {
    root: BTreeMap<String, PlistValue>,
}

impl XmlPlist {
    fn get_string(&self, key: &str) -> Option<&str> {
        match self.root.get(key) {
            Some(PlistValue::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    fn get_bool(&self, key: &str) -> Option<bool> {
        match self.root.get(key) {
            Some(PlistValue::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    fn contains_key(&self, key: &str) -> bool {
        self.root.contains_key(key)
    }

    fn has_url_scheme(&self, target: &str) -> bool {
        let Some(PlistValue::Array(entries)) = self.root.get("CFBundleURLTypes") else {
            return false;
        };
        for entry in entries {
            let PlistValue::Dict(dict) = entry else {
                continue;
            };
            let Some(PlistValue::Array(schemes)) = dict.get("CFBundleURLSchemes") else {
                continue;
            };
            for scheme in schemes {
                if let PlistValue::String(s) = scheme {
                    if s == target {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn parse_xml_plist_file(path: &Path) -> Result<XmlPlist, String> {
    let bytes = fs::read(path).map_err(|e| format!("failed to read Info.plist: {e}"))?;
    if bytes.starts_with(b"bplist") {
        return Err("binary plist format is not supported by offline verifier; expected XML plist".to_owned());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| format!("Info.plist is not valid UTF-8: {e}"))?;
    parse_xml_plist(text)
}

fn parse_xml_plist(input: &str) -> Result<XmlPlist, String> {
    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut parser = XmlPlistParser {
        src: stripped,
        pos: 0,
        depth: 0,
    };
    parser.skip_trivia()?;
    let (tag, self_closing) = parser.parse_open_tag()?;
    if tag != "plist" {
        return Err(format!("expected <plist> root element, found <{tag}>"));
    }
    if self_closing {
        return Err("empty <plist/> element".to_owned());
    }
    parser.skip_trivia()?;
    let root = match parser.parse_value()? {
        PlistValue::Dict(map) => map,
        _ => return Err("expected top-level <dict> inside <plist>".to_owned()),
    };
    Ok(XmlPlist { root })
}

struct XmlPlistParser<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> XmlPlistParser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_trivia(&mut self) -> Result<(), String> {
        loop {
            let trimmed = self.rest().trim_start();
            self.pos = self.src.len() - trimmed.len();
            if self.rest().starts_with("<!--") {
                let end = self
                    .rest()
                    .find("-->")
                    .ok_or_else(|| "unterminated XML comment in Info.plist".to_owned())?;
                self.pos += end + 3;
            } else if self.rest().starts_with("<?") {
                let end = self
                    .rest()
                    .find("?>")
                    .ok_or_else(|| "unterminated XML declaration in Info.plist".to_owned())?;
                self.pos += end + 2;
            } else if self.rest().starts_with("<!") {
                let end = self
                    .rest()
                    .find('>')
                    .ok_or_else(|| "unterminated XML doctype in Info.plist".to_owned())?;
                self.pos += end + 1;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn parse_open_tag(&mut self) -> Result<(String, bool), String> {
        if !self.rest().starts_with('<') || self.rest().starts_with("</") {
            return Err("expected XML opening tag in Info.plist".to_owned());
        }
        self.pos += 1;
        let name_start = self.pos;
        let bytes = self.src.as_bytes();
        while self.pos < bytes.len()
            && !bytes[self.pos].is_ascii_whitespace()
            && bytes[self.pos] != b'>'
            && bytes[self.pos] != b'/'
        {
            self.pos += 1;
        }
        let name = self.src[name_start..self.pos].to_owned();
        if name.is_empty() {
            return Err("empty XML tag name in Info.plist".to_owned());
        }
        let gt = self
            .rest()
            .find('>')
            .ok_or_else(|| format!("unterminated XML tag <{name}> in Info.plist"))?;
        let attrs = self.rest()[..gt].trim_end();
        let self_closing = attrs.ends_with('/');
        self.pos += gt + 1;
        Ok((name, self_closing))
    }

    fn parse_close_tag(&mut self, expected: &str) -> Result<(), String> {
        self.skip_trivia()?;
        let expected_tag = format!("</{expected}>");
        if self.rest().starts_with(&expected_tag) {
            self.pos += expected_tag.len();
            Ok(())
        } else {
            Err(format!("expected closing tag {expected_tag} in Info.plist"))
        }
    }

    fn read_text_until_close(&mut self, tag: &str) -> Result<String, String> {
        let close = format!("</{tag}>");
        let end = self
            .rest()
            .find(&close)
            .ok_or_else(|| format!("unterminated <{tag}> element in Info.plist"))?;
        let raw = &self.rest()[..end];
        self.pos += end + close.len();
        Ok(decode_xml_entities(raw))
    }

    fn parse_value(&mut self) -> Result<PlistValue, String> {
        self.depth += 1;
        if self.depth > MAX_PLIST_DEPTH {
            return Err("Info.plist nesting depth exceeded".to_owned());
        }
        self.skip_trivia()?;
        let (tag, self_closing) = self.parse_open_tag()?;
        let value = match tag.as_str() {
            "true" => {
                if !self_closing {
                    self.parse_close_tag("true")?;
                }
                PlistValue::Bool(true)
            }
            "false" => {
                if !self_closing {
                    self.parse_close_tag("false")?;
                }
                PlistValue::Bool(false)
            }
            "string" => {
                if self_closing {
                    PlistValue::String(String::new())
                } else {
                    PlistValue::String(self.read_text_until_close("string")?)
                }
            }
            "array" => {
                let mut items = Vec::new();
                if !self_closing {
                    loop {
                        self.skip_trivia()?;
                        if self.rest().starts_with("</array>") {
                            self.pos += "</array>".len();
                            break;
                        }
                        items.push(self.parse_value()?);
                    }
                }
                PlistValue::Array(items)
            }
            "dict" => {
                let mut map = BTreeMap::new();
                if !self_closing {
                    loop {
                        self.skip_trivia()?;
                        if self.rest().starts_with("</dict>") {
                            self.pos += "</dict>".len();
                            break;
                        }
                        let (key_tag, key_self_closing) = self.parse_open_tag()?;
                        if key_tag != "key" {
                            return Err(format!("expected <key> inside <dict>, found <{key_tag}>"));
                        }
                        let key = if key_self_closing {
                            String::new()
                        } else {
                            self.read_text_until_close("key")?
                        };
                        let val = self.parse_value()?;
                        map.insert(key, val);
                    }
                }
                PlistValue::Dict(map)
            }
            other => {
                if !self_closing {
                    let _ = self.read_text_until_close(other)?;
                }
                PlistValue::Other
            }
        };
        self.depth -= 1;
        Ok(value)
    }
}

fn decode_xml_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(tail) = after.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&quot;") {
            out.push('"');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&apos;") {
            out.push('\'');
            rest = tail;
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Checks portable relative path safety (rejects absolute paths, drive letters, `..`, backslashes).
pub fn is_safe_relative_path(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\\') || raw.contains('\0') {
        return false;
    }
    if raw.starts_with('/') {
        return false;
    }
    if raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':' {
        return false;
    }
    for comp in Path::new(raw).components() {
        if !matches!(comp, Component::Normal(_)) {
            return false;
        }
    }
    true
}

fn read_u16_le(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

fn read_u32_le(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

fn read_u32_be(bytes: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha256::sha256_hex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mpt-quality-audit-{prefix}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn build_pe64(subsystem: u16, clr_rva: u32, clr_size: u32, extra_payload: &[u8]) -> Vec<u8> {
        let pe_off = 0x80usize;
        let opt_size = 240usize;
        let tail_start = (pe_off + 4 + 20 + opt_size).max(0x200);
        let mut buf = vec![0u8; tail_start + extra_payload.len()];
        buf[0] = b'M';
        buf[1] = b'Z';
        buf[0x3c..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        let coff = pe_off + 4;
        buf[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes());
        buf[coff + 16..coff + 18].copy_from_slice(&(opt_size as u16).to_le_bytes());
        let opt = coff + 20;
        buf[opt..opt + 2].copy_from_slice(&0x020bu16.to_le_bytes());
        buf[opt + 68..opt + 70].copy_from_slice(&subsystem.to_le_bytes());
        buf[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        let clr_off = opt + 112 + 14 * 8;
        buf[clr_off..clr_off + 4].copy_from_slice(&clr_rva.to_le_bytes());
        buf[clr_off + 4..clr_off + 8].copy_from_slice(&clr_size.to_le_bytes());
        buf[tail_start..tail_start + extra_payload.len()].copy_from_slice(extra_payload);
        buf
    }

    fn write_clean_windows_flat(dir: &Path) -> Vec<JsonValue> {
        let mut files_json = Vec::new();
        for &name in WINDOWS_REQUIRED_BINARIES {
            let filename = format!("{name}.exe");
            let subsystem = if name == "MyPowerTools" { 2 } else { 3 };
            let bytes = build_pe64(subsystem, 0, 0, b"clean native rust binary");
            fs::write(dir.join(&filename), &bytes).expect("write exe");
            files_json.push(
                JsonObj::new()
                    .insert("path", JsonValue::String(filename))
                    .insert("sha256", JsonValue::String(sha256_hex(&bytes)))
                    .build(),
            );
        }
        files_json
    }

    #[test]
    fn windows_flat_permits_only_exact_expected_rust_shell_binary() {
        let dir = TempDir::new("exact-shell");
        let files_json = write_clean_windows_flat(dir.path());
        let manifest_path = dir.path().join("manifest.json");
        let manifest = JsonObj::new()
            .insert("algorithm", JsonValue::String("sha256".to_owned()))
            .insert("files", JsonValue::Array(files_json))
            .build();
        fs::write(&manifest_path, manifest.to_json_pretty()).expect("write manifest");

        let mut opts = AuditOptions {
            platform: Platform::Windows,
            manifest_path: Some(manifest_path),
            strict: true,
            ..AuditOptions::default()
        };
        let clean = audit_release(dir.path(), &opts).expect("audit clean");
        assert!(clean.passed, "findings={:?}", clean.findings);
        assert!(clean.dotnet_clean);
        assert_eq!(clean.binaries.len(), WINDOWS_REQUIRED_BINARIES.len());
        assert!(
            !clean
                .findings
                .iter()
                .any(|f| f.code == "legacy_dotnet_host")
        );

        // CLR header, .NET marker, console subsystem, and tampering on MyPowerTools.exe still fail.
        let orig_shell = fs::read(dir.path().join("MyPowerTools.exe")).expect("read shell");
        fs::write(
            dir.path().join("MyPowerTools.exe"),
            build_pe64(2, 0x2000, 72, b""),
        )
        .expect("write managed shell");
        let clr = audit_release(dir.path(), &opts).expect("audit clr shell");
        assert!(!clr.passed);
        assert!(!clr.dotnet_clean);
        assert!(
            clr.findings
                .iter()
                .any(|f| f.code == "dotnet_clr_header" && f.path == "MyPowerTools.exe")
        );

        fs::write(
            dir.path().join("MyPowerTools.exe"),
            build_pe64(2, 0, 0, b"Microsoft.NETCore.App"),
        )
        .expect("write marker shell");
        let marker = audit_release(dir.path(), &opts).expect("audit marker shell");
        assert!(!marker.passed);
        assert!(!marker.dotnet_clean);
        assert!(
            marker
                .findings
                .iter()
                .any(|f| f.code == "dotnet_runtime_marker" && f.path == "MyPowerTools.exe")
        );

        fs::write(
            dir.path().join("MyPowerTools.exe"),
            build_pe64(3, 0, 0, b"clean native rust binary"),
        )
        .expect("write console shell");
        let cui = audit_release(dir.path(), &opts).expect("audit cui shell");
        assert!(!cui.passed);
        assert!(
            cui.findings
                .iter()
                .any(|f| f.code == "shell_console_subsystem" && f.path == "MyPowerTools.exe")
        );

        fs::write(
            dir.path().join("MyPowerTools.exe"),
            build_pe64(2, 0, 0, b"tampered native shell"),
        )
        .expect("write tampered shell");
        let tampered = audit_release(dir.path(), &opts).expect("audit tampered shell");
        assert!(!tampered.passed);
        assert!(
            tampered
                .findings
                .iter()
                .any(|f| f.code == "manifest_hash_mismatch" && f.path == "MyPowerTools.exe")
        );

        // Restore clean shell; verify legacy/sidecar/misplaced mypowertools.* remain rejected.
        fs::write(dir.path().join("MyPowerTools.exe"), &orig_shell).expect("restore shell");
        opts.allowed_rust_sidecars
            .insert("MyPowerTools.Sidecar".to_owned());
        for bad_rel in [
            "MyPowerTools.Shell.Avalonia.exe",
            "MyPowerTools.Runner.exe",
            "MyPowerTools.Core.dll",
            "MyPowerTools.Sidecar.exe",
            "Shell/MyPowerTools.exe",
        ] {
            let target = dir.path().join(bad_rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).expect("create parent");
            }
            fs::write(&target, build_pe64(2, 0, 0, b"clean native rust")).expect("write bad");
        }
        let bad = audit_release(dir.path(), &opts).expect("audit bad prefixed");
        assert!(!bad.passed);
        assert!(!bad.dotnet_clean);
        for bad_rel in [
            "MyPowerTools.Shell.Avalonia.exe",
            "MyPowerTools.Runner.exe",
            "MyPowerTools.Core.dll",
            "MyPowerTools.Sidecar.exe",
            "Shell/MyPowerTools.exe",
        ] {
            assert!(
                bad.findings
                    .iter()
                    .any(|f| f.code == "legacy_dotnet_host" && f.path == bad_rel),
                "expected legacy_dotnet_host for {bad_rel}, got {:?}",
                bad.findings
            );
        }
        assert!(
            bad.findings
                .iter()
                .any(|f| f.code == "wrong_binary_layout" && f.path == "Shell/MyPowerTools.exe")
        );

        // Wrong-case filename at Windows flat root must remain rejected.
        let wrong_case = TempDir::new("wrong-case-shell");
        for &name in WINDOWS_REQUIRED_BINARIES {
            let filename = if name == "MyPowerTools" {
                "mypowertools.exe".to_owned()
            } else {
                format!("{name}.exe")
            };
            let subsystem = if name == "MyPowerTools" { 2 } else { 3 };
            fs::write(
                wrong_case.path().join(filename),
                build_pe64(subsystem, 0, 0, b"clean native rust binary"),
            )
            .expect("write wrong-case fixture");
        }
        let case_opts = AuditOptions {
            platform: Platform::Windows,
            strict: true,
            ..AuditOptions::default()
        };
        let case_rep = audit_release(wrong_case.path(), &case_opts).expect("audit wrong case");
        assert!(!case_rep.passed);
        assert!(!case_rep.dotnet_clean);
        assert!(
            case_rep
                .findings
                .iter()
                .any(|f| f.code == "legacy_dotnet_host" && f.path == "mypowertools.exe")
        );

        // MyPowerTools.exe when not listed in expected_binaries (even if allowlisted as sidecar)
        // must remain rejected.
        let unexpected = TempDir::new("unexpected-shell");
        fs::write(
            unexpected.path().join("mpt-core.exe"),
            build_pe64(3, 0, 0, b"clean native rust binary"),
        )
        .expect("write mpt-core");
        fs::write(
            unexpected.path().join("MyPowerTools.exe"),
            build_pe64(2, 0, 0, b"clean native rust binary"),
        )
        .expect("write shell");
        let mut unexpected_opts = AuditOptions {
            platform: Platform::Windows,
            expected_binaries: vec!["mpt-core".to_owned()],
            strict: true,
            ..AuditOptions::default()
        };
        unexpected_opts
            .allowed_rust_sidecars
            .insert("MyPowerTools".to_owned());
        let unexpected_rep =
            audit_release(unexpected.path(), &unexpected_opts).expect("audit unexpected shell");
        assert!(!unexpected_rep.passed);
        assert!(!unexpected_rep.dotnet_clean);
        assert!(
            unexpected_rep
                .findings
                .iter()
                .any(|f| f.code == "legacy_dotnet_host" && f.path == "MyPowerTools.exe")
        );

        // MyPowerTools.exe inside a macOS bundle layout must remain rejected.
        let mac_dir = TempDir::new("macos-exe-shell");
        let app = mac_dir.path().join("MyPowerTools.app");
        fs::create_dir_all(app.join("Contents/MacOS")).expect("create macos dir");
        fs::write(
            app.join("Contents/MacOS/MyPowerTools.exe"),
            build_pe64(2, 0, 0, b"wrong platform"),
        )
        .expect("write macos exe");
        let mac_opts = AuditOptions {
            platform: Platform::MacOs,
            layout: ReleaseLayout::MacOsApp,
            strict: true,
            ..AuditOptions::default()
        };
        let mac_rep = audit_release(&app, &mac_opts).expect("audit macos exe");
        assert!(!mac_rep.passed);
        assert!(!mac_rep.dotnet_clean);
        assert!(mac_rep.findings.iter().any(|f| {
            f.code == "legacy_dotnet_host" && f.path == "Contents/MacOS/MyPowerTools.exe"
        }));
        assert!(mac_rep.findings.iter().any(|f| {
            f.code == "wrong_binary_layout" && f.path == "Contents/MacOS/MyPowerTools.exe"
        }));
    }
}
