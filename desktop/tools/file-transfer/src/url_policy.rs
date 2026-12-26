use std::net::IpAddr;

use anyhow::bail;

use crate::files::is_tail_address;

pub const TRUSTED_TAIL_RELAY_HOST: &str = "mpt-relay.tail.lixinrui000.cn";
pub const TRUSTED_TAIL_RELAY_PORT: u16 = 80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub has_userinfo: bool,
    pub has_query: bool,
    pub has_fragment: bool,
}

/// Parses an absolute HTTP/HTTPS URL strictly without pulling an external URL crate.
pub fn parse_http_url(raw: &str) -> anyhow::Result<ParsedUrl> {
    let trimmed = raw.trim();
    let (scheme_raw, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| anyhow::anyhow!("OpenList 请使用 HTTPS，或 Tailscale IP 上的 HTTP 地址。"))?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        bail!("OpenList 请使用 HTTPS，或 Tailscale IP 上的 HTTP 地址。");
    }

    let (rest_no_frag, has_fragment) = match rest.split_once('#') {
        Some((before, after)) => (before, !after.is_empty() || rest.contains('#')),
        None => (rest, false),
    };
    let (rest_no_query, has_query) = match rest_no_frag.split_once('?') {
        Some((before, _)) => (before, true),
        None => (rest_no_frag, false),
    };
    let authority = rest_no_query
        .split_once('/')
        .map(|(auth, _)| auth)
        .unwrap_or(rest_no_query);
    if authority.is_empty() {
        bail!("WebDAV 地址缺少主机名。");
    }

    let (has_userinfo, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hp)) => (!userinfo.is_empty() || authority.contains('@'), hp),
        None => (false, authority),
    };
    if hostport.is_empty() {
        bail!("WebDAV 地址缺少主机名。");
    }

    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if let Some(after_bracket) = hostport.strip_prefix('[') {
        let (ipv6_host, tail) = after_bracket
            .split_once(']')
            .ok_or_else(|| anyhow::anyhow!("WebDAV IPv6 地址格式无效。"))?;
        if tail.is_empty() {
            (ipv6_host.to_string(), default_port)
        } else if let Some(port_str) = tail.strip_prefix(':') {
            let p: u16 = port_str
                .parse()
                .map_err(|_| anyhow::anyhow!("WebDAV 地址端口无效。"))?;
            if p == 0 {
                bail!("WebDAV 地址端口无效。");
            }
            (ipv6_host.to_string(), p)
        } else {
            bail!("WebDAV IPv6 地址格式无效。");
        }
    } else if let Some((h, port_str)) = hostport.rsplit_once(':') {
        let p: u16 = port_str
            .parse()
            .map_err(|_| anyhow::anyhow!("WebDAV 地址端口无效。"))?;
        if p == 0 {
            bail!("WebDAV 地址端口无效。");
        }
        (h.to_string(), p)
    } else {
        (hostport.to_string(), default_port)
    };

    if host.is_empty() || host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("WebDAV 地址主机名无效。");
    }

    Ok(ParsedUrl {
        scheme,
        host,
        port,
        has_userinfo,
        has_query,
        has_fragment,
    })
}

pub fn is_trusted_http_relay(parsed: &ParsedUrl) -> bool {
    parsed.scheme == "http"
        && parsed.host.eq_ignore_ascii_case(TRUSTED_TAIL_RELAY_HOST)
        && parsed.port == TRUSTED_TAIL_RELAY_PORT
        && !parsed.has_userinfo
}

/// Validates a WebDAV / OpenList URL matching legacy `OpenListClient.ValidateUrl`.
pub fn validate_webdav_url(raw: &str) -> anyhow::Result<ParsedUrl> {
    let parsed = parse_http_url(raw)?;
    if parsed.has_userinfo || parsed.has_query || parsed.has_fragment {
        bail!("WebDAV 地址不能包含账号、查询参数或片段。");
    }
    if parsed.scheme == "https" {
        return Ok(parsed);
    }
    if is_trusted_http_relay(&parsed) {
        return Ok(parsed);
    }
    if parsed.scheme == "http" {
        if let Ok(ip) = parsed.host.parse::<IpAddr>() {
            if is_loopback_addr(ip) || is_tail_address(ip) {
                return Ok(parsed);
            }
        }
    }
    bail!("OpenList 请使用 HTTPS，或 Tailscale IP 上的 HTTP 地址。");
}

pub fn same_authority(left: &ParsedUrl, right: &ParsedUrl) -> bool {
    left.port == right.port && left.host.eq_ignore_ascii_case(&right.host)
}

fn is_loopback_addr(ip: IpAddr) -> bool {
    match crate::files::unmap_ipv4(ip) {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}
