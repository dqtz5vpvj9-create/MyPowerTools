//! Command-line parser matching `mpt-web` and `MyPowerTools.WebToolHost` flags.

use std::time::Duration;

use url::Url;

use crate::cloud_auth::CloudProvider;
use crate::error::HostError;
use crate::lifecycle::validate_parent_pid;
use crate::manager::DEFAULT_IDLE_SUSPEND_AFTER;
use crate::policy::{
    NormalizedOrigin, OriginPolicy, SurfaceKind, WebPrivileges, is_supported_tool_id,
    parse_supported_web_uri,
};
use crate::quick_panel::ExternalFallbackPolicy;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Surface(SurfaceLaunchArgs),
    CloudLogin(CloudProvider),
    Help,
    Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceLaunchArgs {
    pub tool_id: String,
    pub source: Url,
    pub origin_policy: OriginPolicy,
    pub parent_pid: u32,
    pub parent_hwnd: Option<isize>,
    pub surface_kind: SurfaceKind,
    pub allow_external_fallback: bool,
    pub privileges: WebPrivileges,
    pub idle_suspend_after: Duration,
    pub pinned: bool,
}

pub fn usage_text() -> &'static str {
    "Usage:\n  \
     mpt-web --tool <id> --source <url> [--allowed-origin <origin>]... --parent-pid <pid> \\\n          \
             [--parent-hwnd <hwnd>] [--quick-panel] [--allow-external-fallback] \\\n          \
             [--allow-privilege <name>]... [--idle-suspend-secs <secs>] [--pinned]\n  \
     mpt-web --cloud-login quark|baidu\n  \
     mpt-web --help | --version\n"
}

/// Parses CLI arguments (excluding `argv[0]`).
pub fn parse_cli_args<I, S>(args: I) -> Result<CliCommand, HostError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    if items.is_empty() {
        return Err(HostError::invalid_argument(
            "Missing command-line arguments.",
        ));
    }
    if items.len() == 1 {
        if items[0] == "--help" || items[0] == "-h" {
            return Ok(CliCommand::Help);
        }
        if items[0] == "--version" || items[0] == "-V" {
            return Ok(CliCommand::Version);
        }
    }
    if items.first().is_some_and(|a| a == "--cloud-login") {
        if items.len() != 2 {
            return Err(HostError::invalid_argument(
                "--cloud-login accepts exactly one provider argument ('quark' or 'baidu') and no other flags.",
            ));
        }
        let provider = CloudProvider::parse(&items[1])?;
        return Ok(CliCommand::CloudLogin(provider));
    }

    let mut tool_id: Option<String> = None;
    let mut source: Option<Url> = None;
    let mut explicit_origins: Vec<NormalizedOrigin> = Vec::new();
    let mut parent_pid: Option<u32> = None;
    let mut parent_hwnd: Option<isize> = None;
    let mut quick_panel = false;
    let mut allow_external_fallback = false;
    let mut privileges = WebPrivileges::none();
    let mut idle_suspend_after = DEFAULT_IDLE_SUSPEND_AFTER;
    let mut pinned = false;

    let mut i = 0;
    while i < items.len() {
        let flag = items[i].as_str();
        match flag {
            "--tool" => {
                i += 1;
                let value = items
                    .get(i)
                    .ok_or_else(|| HostError::invalid_argument("--tool requires a value."))?;
                if !is_supported_tool_id(value) {
                    return Err(HostError::invalid_argument(
                        "Invalid --tool identifier.",
                    ));
                }
                tool_id = Some(value.clone());
            }
            "--source" => {
                i += 1;
                let value = items
                    .get(i)
                    .ok_or_else(|| HostError::invalid_argument("--source requires a URL."))?;
                source = Some(parse_supported_web_uri(value)?);
            }
            "--allowed-origin" => {
                i += 1;
                let value = items.get(i).ok_or_else(|| {
                    HostError::invalid_argument("--allowed-origin requires an origin URL.")
                })?;
                let parsed = parse_supported_web_uri(value)?;
                explicit_origins.push(NormalizedOrigin::from_url(&parsed)?);
            }
            "--parent-pid" => {
                i += 1;
                let value = items
                    .get(i)
                    .ok_or_else(|| HostError::invalid_argument("--parent-pid requires a PID."))?;
                let pid = value
                    .parse::<u32>()
                    .map_err(|_| HostError::invalid_argument("--parent-pid must be a positive integer."))?;
                validate_parent_pid(pid)?;
                parent_pid = Some(pid);
            }
            "--parent-hwnd" => {
                i += 1;
                let value = items
                    .get(i)
                    .ok_or_else(|| HostError::invalid_argument("--parent-hwnd requires a handle."))?;
                let hwnd = value.parse::<isize>().map_err(|_| {
                    HostError::invalid_argument("--parent-hwnd must be an integer handle.")
                })?;
                if hwnd == 0 {
                    return Err(HostError::invalid_argument(
                        "--parent-hwnd must be non-zero.",
                    ));
                }
                parent_hwnd = Some(hwnd);
            }
            "--quick-panel" => {
                quick_panel = true;
            }
            "--allow-external-fallback" => {
                allow_external_fallback = true;
            }
            "--allow-privilege" => {
                i += 1;
                let value = items.get(i).ok_or_else(|| {
                    HostError::invalid_argument("--allow-privilege requires a privilege name.")
                })?;
                privileges.grant_by_name(value)?;
            }
            "--idle-suspend-secs" => {
                i += 1;
                let value = items.get(i).ok_or_else(|| {
                    HostError::invalid_argument("--idle-suspend-secs requires seconds.")
                })?;
                let secs = value.parse::<u64>().map_err(|_| {
                    HostError::invalid_argument("--idle-suspend-secs must be a positive integer.")
                })?;
                if secs == 0 {
                    return Err(HostError::invalid_argument(
                        "--idle-suspend-secs must be greater than 0.",
                    ));
                }
                idle_suspend_after = Duration::from_secs(secs);
            }
            "--pinned" => {
                pinned = true;
            }
            "--cloud-login" => {
                return Err(HostError::invalid_argument(
                    "--cloud-login cannot be combined with web surface flags.",
                ));
            }
            other => {
                return Err(HostError::invalid_argument(format!(
                    "Unknown argument '{other}'."
                )));
            }
        }
        i += 1;
    }

    let tool_id = tool_id.ok_or_else(|| HostError::invalid_argument("--tool is required."))?;
    let source = source.ok_or_else(|| HostError::invalid_argument("--source is required."))?;
    let parent_pid =
        parent_pid.ok_or_else(|| HostError::invalid_argument("--parent-pid is required."))?;

    let surface_kind = if quick_panel {
        SurfaceKind::QuickPanel
    } else {
        SurfaceKind::ToolSurface
    };

    if allow_external_fallback {
        ExternalFallbackPolicy::evaluate(surface_kind, true, &source)?;
    }

    let origin_policy = if explicit_origins.is_empty() {
        OriginPolicy::from_explicit_origins(vec![NormalizedOrigin::from_url(&source)?])?
    } else {
        OriginPolicy::from_explicit_origins(explicit_origins)?
    };

    if !origin_policy.is_navigation_allowed(&source, false) {
        return Err(origin_policy.reject_error(source.as_str()));
    }

    Ok(CliCommand::Surface(SurfaceLaunchArgs {
        tool_id,
        source,
        origin_policy,
        parent_pid,
        parent_hwnd,
        surface_kind,
        allow_external_fallback,
        privileges: privileges.effective_for(surface_kind),
        idle_suspend_after,
        pinned,
    }))
}
