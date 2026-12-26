//! Origin validation, opt-in privilege flags, and privacy boundary rules.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::HostError;
use crate::redact::sanitize_url_for_log;

pub const MAX_TOOL_ID_LENGTH: usize = 80;

/// Distinguishes quick web panels, full tool web surfaces, and protected cloud logins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SurfaceKind {
    /// Full web-surface tool manifest. Native external browser fallback is NOT permitted.
    ToolSurface,
    /// Quick web panel (`{ "title", "url" }`). Native external browser fallback is allowed
    /// only when `open_external` is explicitly enabled.
    QuickPanel,
    /// Isolated provider sign-in window. Zero privileges, ephemeral store, no fallback.
    CloudLogin,
}

/// Opt-in privileges for a hosted web surface.
///
/// Every capability defaults to `false` (denied). `host_objects` is permanently forbidden
/// and cannot be enabled through any API or CLI flag.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WebPrivileges {
    pub bridge: bool,
    pub camera: bool,
    pub microphone: bool,
    pub geolocation: bool,
    pub notifications: bool,
    pub clipboard_read: bool,
    pub downloads: bool,
    pub context_menu: bool,
    pub dev_tools: bool,
    pub autofill: bool,
    pub password_autosave: bool,
    pub script_dialogs: bool,
    pub external_drop: bool,
    pub manual_navigation: bool,
}

impl WebPrivileges {
    /// Zero privileges enabled — mandatory for cloud login and default for new surfaces.
    pub const fn none() -> Self {
        Self {
            bridge: false,
            camera: false,
            microphone: false,
            geolocation: false,
            notifications: false,
            clipboard_read: false,
            downloads: false,
            context_menu: false,
            dev_tools: false,
            autofill: false,
            password_autosave: false,
            script_dialogs: false,
            external_drop: false,
            manual_navigation: false,
        }
    }

    /// Host objects are never exposed to web content.
    pub const fn host_objects_allowed(&self) -> bool {
        false
    }

    /// Enable a single privilege by its canonical CLI/manifest name.
    pub fn grant_by_name(&mut self, name: &str) -> Result<(), HostError> {
        match name.trim().to_ascii_lowercase().as_str() {
            "bridge" => self.bridge = true,
            "camera" => self.camera = true,
            "microphone" => self.microphone = true,
            "geolocation" => self.geolocation = true,
            "notifications" => self.notifications = true,
            "clipboard-read" => self.clipboard_read = true,
            "downloads" => self.downloads = true,
            "context-menu" => self.context_menu = true,
            "dev-tools" => self.dev_tools = true,
            "autofill" => self.autofill = true,
            "password-autosave" => self.password_autosave = true,
            "script-dialogs" => self.script_dialogs = true,
            "external-drop" => self.external_drop = true,
            "manual-navigation" => self.manual_navigation = true,
            "host-objects" | "hostobjects" => {
                return Err(HostError::privilege_denied(
                    "hostObjects is permanently disabled by WebHost policy.",
                ));
            }
            other => {
                return Err(HostError::invalid_argument(format!(
                    "Unknown privilege '{other}'."
                )));
            }
        }
        Ok(())
    }

    pub fn has_any(&self) -> bool {
        *self != Self::none()
    }

    /// Effective privileges for a given surface kind (cloud login always forces `none()`).
    pub const fn effective_for(self, kind: SurfaceKind) -> Self {
        match kind {
            SurfaceKind::CloudLogin => Self::none(),
            SurfaceKind::ToolSurface | SurfaceKind::QuickPanel => self,
        }
    }

    pub fn permission_allowed(&self, permission: WebPermission) -> bool {
        match permission {
            WebPermission::Camera => self.camera,
            WebPermission::Microphone => self.microphone,
            WebPermission::Geolocation => self.geolocation,
            WebPermission::Notifications => self.notifications,
            WebPermission::ClipboardRead => self.clipboard_read,
            WebPermission::Other => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebPermission {
    Camera,
    Microphone,
    Geolocation,
    Notifications,
    ClipboardRead,
    Other,
}

/// Validates a tool ID matching `WebSurfaceHostWindow.IsSupportedToolId` plus traversal safety.
pub fn is_supported_tool_id(tool_id: &str) -> bool {
    if tool_id.is_empty() || tool_id.len() > MAX_TOOL_ID_LENGTH {
        return false;
    }
    if tool_id.starts_with('.') || tool_id.ends_with('.') || tool_id.contains("..") {
        return false;
    }
    tool_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validates a route ID using the same conservative ASCII identifier rule.
pub fn is_supported_route_id(route_id: &str) -> bool {
    is_supported_tool_id(route_id)
}

/// Parses and validates an absolute `http`, `https`, or `file` URL without embedded userinfo.
pub fn parse_supported_web_uri(raw: &str) -> Result<Url, HostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HostError::origin_not_allowed("Web surface URI is empty."));
    }
    let url = Url::parse(trimmed)
        .map_err(|_| HostError::origin_not_allowed("Web surface URI is not an absolute URL."))?;
    validate_supported_web_url(&url)?;
    Ok(url)
}

pub fn validate_supported_web_url(url: &Url) -> Result<(), HostError> {
    if !matches!(url.scheme(), "http" | "https" | "file") {
        return Err(HostError::origin_not_allowed(format!(
            "Unsupported web surface scheme '{}'.",
            url.scheme()
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(HostError::origin_not_allowed(
            "Web surface URIs must not include embedded credentials.",
        ));
    }
    if matches!(url.scheme(), "http" | "https") && url.host_str().is_none() {
        return Err(HostError::origin_not_allowed(
            "HTTP(S) web surface URI must include a host.",
        ));
    }
    Ok(())
}

/// Parses and validates an absolute `http` or `https` URL without embedded userinfo.
pub fn parse_http_url(raw: &str) -> Result<Url, HostError> {
    let url = parse_supported_web_uri(raw)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(HostError::origin_not_allowed(format!(
            "Only http and https URLs are permitted; got '{}'.",
            url.scheme()
        )));
    }
    Ok(url)
}

/// Canonical normalized origin (`scheme://host[:port]/` for HTTP(S), directory URL for `file://`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NormalizedOrigin {
    Http {
        scheme: String,
        host: String,
        port: u16,
        canonical: String,
    },
    FileDir {
        path: PathBuf,
        canonical: String,
    },
}

impl NormalizedOrigin {
    pub fn from_url(url: &Url) -> Result<Self, HostError> {
        validate_supported_web_url(url)?;
        if url.scheme() == "file" {
            let local_path = url.to_file_path().map_err(|()| {
                HostError::origin_not_allowed("Invalid file:// origin path.")
            })?;
            let dir = if local_path.is_dir() {
                lexical_normalize(&local_path)
            } else {
                local_path
                    .parent()
                    .map(lexical_normalize)
                    .ok_or_else(|| {
                        HostError::origin_not_allowed("File origin has no parent directory.")
                    })?
            };
            let canonical_url = Url::from_directory_path(&dir).map_err(|()| {
                HostError::origin_not_allowed("Could not normalize file:// origin directory.")
            })?;
            return Ok(Self::FileDir {
                path: dir,
                canonical: canonical_url.to_string(),
            });
        }

        let scheme = url.scheme().to_ascii_lowercase();
        let host = url
            .host_str()
            .ok_or_else(|| HostError::origin_not_allowed("Origin URL is missing a host."))?
            .to_ascii_lowercase();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| HostError::origin_not_allowed("Origin URL has no valid port."))?;
        let default_port = if scheme == "https" { 443 } else { 80 };
        let canonical = if port == default_port {
            format!("{scheme}://{host}/")
        } else {
            format!("{scheme}://{host}:{port}/")
        };
        Ok(Self::Http {
            scheme,
            host,
            port,
            canonical,
        })
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Http { canonical, .. } | Self::FileDir { canonical, .. } => canonical.as_str(),
        }
    }

    pub fn is_file(&self) -> bool {
        matches!(self, Self::FileDir { .. })
    }

    pub fn matches_url(&self, target: &Url) -> bool {
        if validate_supported_web_url(target).is_err() {
            return false;
        }
        match self {
            Self::Http {
                scheme, host, port, ..
            } => {
                if target.scheme() == "file" {
                    return false;
                }
                let Some(target_host) = target.host_str() else {
                    return false;
                };
                let Some(target_port) = target.port_or_known_default() else {
                    return false;
                };
                target.scheme().eq_ignore_ascii_case(scheme)
                    && target_host.eq_ignore_ascii_case(host)
                    && target_port == *port
            }
            Self::FileDir { path, .. } => {
                if target.scheme() != "file" {
                    return false;
                }
                let Ok(target_path) = target.to_file_path() else {
                    return false;
                };
                let norm_target = lexical_normalize(&target_path);
                let norm_root = lexical_normalize(path);
                path_starts_with_boundary(&norm_target, &norm_root)
            }
        }
    }
}

/// Shared origin allowlist enforced identically across navigation, subresources, and bridge IPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginPolicy {
    allowed: Vec<NormalizedOrigin>,
}

impl OriginPolicy {
    /// Builds a policy strictly from the given explicit origins (deduplicated).
    /// Used by CLI mode matching `MyPowerTools.WebToolHost`.
    pub fn from_explicit_origins(origins: Vec<NormalizedOrigin>) -> Result<Self, HostError> {
        if origins.is_empty() {
            return Err(HostError::origin_not_allowed(
                "At least one allowed origin is required.",
            ));
        }
        let mut deduped: Vec<NormalizedOrigin> = Vec::new();
        for origin in origins {
            if !deduped
                .iter()
                .any(|existing| existing.as_str().eq_ignore_ascii_case(origin.as_str()))
            {
                deduped.push(origin);
            }
        }
        Ok(Self { allowed: deduped })
    }

    /// Builds a policy ensuring `source`'s normalized origin is always included first,
    /// matching `WebSurfaceNavigationPolicy.Normalize`.
    pub fn normalize_with_source(source: &Url, extra_origins: &[Url]) -> Result<Self, HostError> {
        let source_origin = NormalizedOrigin::from_url(source)?;
        let mut list = vec![source_origin];
        for origin_url in extra_origins {
            let normalized = NormalizedOrigin::from_url(origin_url)?;
            if !list
                .iter()
                .any(|existing| existing.as_str().eq_ignore_ascii_case(normalized.as_str()))
            {
                list.push(normalized);
            }
        }
        Ok(Self { allowed: list })
    }

    pub fn allowed_origins(&self) -> &[NormalizedOrigin] {
        &self.allowed
    }

    pub fn allowed_origin_strings(&self) -> Vec<String> {
        self.allowed.iter().map(|o| o.as_str().to_owned()).collect()
    }

    /// Strict origin check for IPC bridge messages (never bypassed by manual navigation).
    pub fn is_bridge_origin_allowed(&self, source: &Url) -> bool {
        self.allowed.iter().any(|origin| origin.matches_url(source))
    }

    /// Navigation check; manual navigation only relaxes `http`/`https`, never `file://`.
    pub fn is_navigation_allowed(&self, target: &Url, manual_navigation_enabled: bool) -> bool {
        if validate_supported_web_url(target).is_err() {
            return false;
        }
        if manual_navigation_enabled && matches!(target.scheme(), "http" | "https") {
            return true;
        }
        self.is_bridge_origin_allowed(target)
    }

    /// Subresource check used by WebResourceRequested (disallowed receives HTTP 403).
    pub fn is_resource_allowed(&self, target: &Url, manual_navigation_enabled: bool) -> bool {
        self.is_navigation_allowed(target, manual_navigation_enabled)
    }

    /// External browser launch check (`http`/`https` only, no embedded credentials).
    pub fn is_external_url_allowed(target: &Url) -> bool {
        matches!(target.scheme(), "http" | "https")
            && target.username().is_empty()
            && target.password().is_none()
            && target.host_str().is_some()
    }

    /// Formats a safe CSP header value mirroring `MptMacNative.mm`.
    pub fn build_csp(&self) -> String {
        let mut sources = vec!["'self'".to_owned()];
        for origin in &self.allowed {
            if origin.is_file() {
                continue;
            }
            let trimmed = origin.as_str().trim_end_matches('/');
            if !trimmed.is_empty() {
                sources.push(trimmed.to_owned());
            }
        }
        let list = sources.join(" ");
        format!(
            "default-src {list} 'unsafe-inline' 'unsafe-eval' data: blob:; \
             connect-src {list}; \
             img-src {list} data: blob:; \
             media-src {list} data: blob:; \
             frame-src {list}; \
             object-src 'none'; \
             base-uri 'self'"
        )
    }

    /// Safe error helper that never logs URL queries, fragments, or credentials.
    pub fn reject_error(&self, target: &str) -> HostError {
        HostError::origin_not_allowed(format!(
            "Blocked by MyPowerTools Web Surface origin policy: {}",
            sanitize_url_for_log(target)
        ))
    }
}

/// Privacy boundary rules for web surface storage and isolation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivacyBoundary {
    pub tool_id: String,
    pub surface_kind: SurfaceKind,
    pub persistent_profile_dir: Option<PathBuf>,
    pub non_persistent_store: bool,
    pub strip_referer_on_cross_origin: bool,
    pub isolate_from_other_tools: bool,
    pub redact_logs: bool,
}

impl PrivacyBoundary {
    /// Builds an isolated per-tool storage boundary strictly inside `data_root`.
    pub fn for_tool(
        data_root: &Path,
        engine_folder: &str,
        tool_id: &str,
        surface_kind: SurfaceKind,
    ) -> Result<Self, HostError> {
        if !is_supported_tool_id(tool_id) {
            return Err(HostError::policy_violation("Invalid tool id for storage isolation."));
        }
        if surface_kind == SurfaceKind::CloudLogin {
            return Ok(Self::for_cloud_login());
        }
        if engine_folder.is_empty()
            || !engine_folder
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(HostError::policy_violation("Invalid web engine folder name."));
        }
        let root = lexical_normalize(data_root);
        let profile = lexical_normalize(&root.join(engine_folder).join(tool_id).join("WebToolHost"));
        if !path_starts_with_boundary(&profile, &root) {
            return Err(HostError::policy_violation(
                "Resolved web profile escaped the data root boundary.",
            ));
        }
        Ok(Self {
            tool_id: tool_id.to_owned(),
            surface_kind,
            persistent_profile_dir: Some(profile),
            non_persistent_store: false,
            strip_referer_on_cross_origin: true,
            isolate_from_other_tools: true,
            redact_logs: true,
        })
    }

    /// Ephemeral, non-persistent boundary mandatory for cloud provider sign-in.
    pub fn for_cloud_login() -> Self {
        Self {
            tool_id: "cloud-login".to_owned(),
            surface_kind: SurfaceKind::CloudLogin,
            persistent_profile_dir: None,
            non_persistent_store: true,
            strip_referer_on_cross_origin: true,
            isolate_from_other_tools: true,
            redact_logs: true,
        }
    }
}

pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.push(component.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn path_starts_with_boundary(candidate: &Path, root: &Path) -> bool {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        let mut c_iter = candidate.components();
        for r_comp in root.components() {
            let Some(c_comp) = c_iter.next() else {
                return false;
            };
            let r_str = r_comp.as_os_str().to_string_lossy();
            let c_str = c_comp.as_os_str().to_string_lossy();
            if !r_str.eq_ignore_ascii_case(&c_str) {
                return false;
            }
        }
        true
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        candidate.starts_with(root)
    }
}
