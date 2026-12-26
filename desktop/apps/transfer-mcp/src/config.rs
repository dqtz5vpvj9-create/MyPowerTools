//! Runtime configuration and bearer-token loading for `mpt-transfer-mcp`.

use std::path::Path;

use anyhow::{Context, Result, anyhow};

/// Environment variable pointing to the private HTTP MCP bearer token file.
pub const TOKEN_FILE_ENV: &str = "MPT_MCP_TOKEN_FILE";

/// Environment variable overriding the loopback TCP port (default `17843`).
pub const PORT_ENV: &str = "MPT_MCP_PORT";

/// Environment variable overriding the Runner HostControl IPC endpoint address.
pub const ENDPOINT_ENV: &str = "MPT_ENDPOINT_ADDRESS";

/// Default loopback TCP port matching `MyPowerTools.TransferMcp`.
pub const DEFAULT_PORT: u16 = 17843;

/// Minimum accepted bearer token length after trimming.
pub const MIN_TOKEN_LEN: usize = mpt_protocol::MIN_TOKEN_LEN;

/// Validated runtime settings for the HTTP MCP server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub secret: String,
    pub port: u16,
    pub endpoint_address: Option<String>,
}

impl ServerConfig {
    /// Loads and validates server configuration from process environment variables.
    pub fn from_env() -> Result<Self> {
        let token_file = std::env::var(TOKEN_FILE_ENV)
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow!("{TOKEN_FILE_ENV} must identify a private token file."))?;
        let secret = load_token_from_file(Path::new(&token_file))?;

        let raw_port = std::env::var(PORT_ENV).ok();
        let port = parse_port(raw_port.as_deref())?;

        let endpoint_address = std::env::var(ENDPOINT_ENV)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        Ok(Self {
            secret,
            port,
            endpoint_address,
        })
    }
}

/// Reads and validates the private MCP bearer token file.
pub fn load_token_from_file(path: &Path) -> Result<String> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read {TOKEN_FILE_ENV} '{}'.", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.len() < MIN_TOKEN_LEN {
        return Err(anyhow!(
            "MCP token must contain at least {MIN_TOKEN_LEN} characters."
        ));
    }
    Ok(trimmed.to_owned())
}

/// Parses `MPT_MCP_PORT`, defaulting to [`DEFAULT_PORT`] when unset.
pub fn parse_port(raw: Option<&str>) -> Result<u16> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_PORT);
    };
    let trimmed = raw.trim();
    let port = trimmed
        .parse::<u16>()
        .with_context(|| format!("Invalid {PORT_ENV} value '{trimmed}'."))?;
    if port == 0 {
        return Err(anyhow!("{PORT_ENV} must be between 1 and 65535."));
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_file(label: &str, contents: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mpt-transfer-mcp-cfg-{label}-{}-{nanos}.tok",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn loads_valid_trimmed_token_and_rejects_short_token() {
        let good_secret = "a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6";
        let good_path = temp_file("good", &format!("  {good_secret}\r\n"));
        let loaded = load_token_from_file(&good_path).unwrap();
        let _ = std::fs::remove_file(&good_path);
        assert_eq!(loaded, good_secret);

        let short_path = temp_file("short", "too-short-token");
        let err = load_token_from_file(&short_path).unwrap_err();
        let _ = std::fs::remove_file(&short_path);
        assert!(err.to_string().contains("32"));
    }

    #[test]
    fn parses_port_defaults_and_bounds() {
        assert_eq!(parse_port(None).unwrap(), DEFAULT_PORT);
        assert_eq!(parse_port(Some(" 18000 ")).unwrap(), 18000);
        assert!(parse_port(Some("0")).is_err());
        assert!(parse_port(Some("70000")).is_err());
        assert!(parse_port(Some("abc")).is_err());
    }
}
