//! macOS `adb.devices` provider mirroring `src/MyPowerTools.Platform.Mac/MacAdbDeviceProvider.cs`.
//!
//! Resolves `adb` from `PATH` first and then well-known macOS install locations because
//! launchd-started GUI processes inherit a minimal `PATH`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Timeout applied to `adb devices -l` discovery passes.
pub const ADB_SCAN_TIMEOUT: Duration = Duration::from_secs(8);

/// One entry parsed from `adb devices -l`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacAdbDevice {
    pub id: String,
    pub state: String,
    pub model: String,
    pub product: String,
    pub transport_id: String,
}

impl MacAdbDevice {
    pub fn is_online(&self) -> bool {
        self.state.eq_ignore_ascii_case("device")
    }
}

/// Outcome of an adb discovery pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacAdbDiscoveryResult {
    pub success: bool,
    pub state: String,
    pub message: String,
    pub adb_path: String,
    pub devices: Vec<MacAdbDevice>,
}

/// Returns the well-known macOS `adb` install locations for the given home directory.
pub fn well_known_adb_paths(home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(3);
    if let Some(home) = home {
        paths.push(
            home.join("Library")
                .join("Android")
                .join("sdk")
                .join("platform-tools")
                .join("adb"),
        );
    }
    paths.push(PathBuf::from("/opt/homebrew/bin/adb"));
    paths.push(PathBuf::from("/usr/local/bin/adb"));
    paths
}

/// Resolves `adb` using explicit `PATH` value, optional home dir, and existence predicate.
pub fn resolve_adb_path_with<F>(
    path_env: &str,
    home: Option<&Path>,
    mut exists: F,
) -> Option<PathBuf>
where
    F: FnMut(&Path) -> bool,
{
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join("adb");
        if exists(&candidate) {
            return Some(candidate);
        }
    }

    well_known_adb_paths(home)
        .into_iter()
        .find(|candidate| exists(candidate))
}

/// Resolves `adb` on the current host.
pub fn resolve_adb_path() -> Option<PathBuf> {
    let path_env = std::env::var("PATH").unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_adb_path_with(&path_env, home.as_deref(), |p| p.is_file())
}

/// Parses `adb devices -l` stdout into structured device rows.
pub fn parse_adb_devices(output: &str) -> Vec<MacAdbDevice> {
    let mut devices = Vec::new();
    for raw_line in output.replace("\r\n", "\n").split('\n') {
        let line = raw_line.trim();
        if line.is_empty()
            || line
                .get(..15)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("List of devices"))
            || line.starts_with('*')
        {
            continue;
        }
        let columns: Vec<&str> = line.split_whitespace().collect();
        if columns.len() < 2 {
            continue;
        }
        let mut attributes: BTreeMap<String, &str> = BTreeMap::new();
        for token in &columns[2..] {
            if let Some((key, value)) = token.split_once(':') {
                attributes.insert(key.to_ascii_lowercase(), value);
            }
        }
        let model = attributes
            .get("model")
            .copied()
            .unwrap_or("Unknown device")
            .replace('_', " ");
        let product = attributes.get("product").copied().unwrap_or("").to_owned();
        let transport_id = attributes
            .get("transport_id")
            .copied()
            .unwrap_or("")
            .to_owned();
        devices.push(MacAdbDevice {
            id: columns[0].to_owned(),
            state: columns[1].to_owned(),
            model,
            product,
            transport_id,
        });
    }
    devices
}

/// Lists attached Android devices via `adb devices -l` on macOS.
pub fn list_devices() -> MacAdbDiscoveryResult {
    #[cfg(not(target_os = "macos"))]
    {
        MacAdbDiscoveryResult {
            success: false,
            state: "unsupported".to_owned(),
            message: "The macOS adb provider runs only on macOS.".to_owned(),
            adb_path: String::new(),
            devices: Vec::new(),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let Some(adb_path) = resolve_adb_path() else {
            let searched = well_known_adb_paths(home.as_deref())
                .into_iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            return MacAdbDiscoveryResult {
                success: false,
                state: "missing".to_owned(),
                message: format!("adb was not found on PATH or at {searched}."),
                adb_path: String::new(),
                devices: Vec::new(),
            };
        };
        list_devices_at(&adb_path, ADB_SCAN_TIMEOUT)
    }
}

#[cfg(target_os = "macos")]
fn list_devices_at(adb_path: &Path, timeout: Duration) -> MacAdbDiscoveryResult {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let path_str = adb_path.display().to_string();
    let mut child = match Command::new(adb_path)
        .args(["devices", "-l"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            return MacAdbDiscoveryResult {
                success: false,
                state: "missing".to_owned(),
                message: format!("{path_str} could not be executed: {err}"),
                adb_path: path_str,
                devices: Vec::new(),
            };
        }
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return MacAdbDiscoveryResult {
                        success: false,
                        state: "failed".to_owned(),
                        message: format!("adb devices -l timed out after {}s.", timeout.as_secs()),
                        adb_path: path_str,
                        devices: Vec::new(),
                    };
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return MacAdbDiscoveryResult {
                    success: false,
                    state: "failed".to_owned(),
                    message: format!("adb devices -l failed while waiting: {err}"),
                    adb_path: path_str,
                    devices: Vec::new(),
                };
            }
        }
    };

    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }

    if !status.success() {
        let code = status.code().unwrap_or(-1);
        let msg = format!("adb devices -l exited with code {code}. {}", stderr.trim())
            .trim_end()
            .to_owned();
        return MacAdbDiscoveryResult {
            success: false,
            state: "failed".to_owned(),
            message: msg,
            adb_path: path_str,
            devices: Vec::new(),
        };
    }

    let devices = parse_adb_devices(&stdout);
    let online = devices.iter().filter(|d| d.is_online()).count();
    MacAdbDiscoveryResult {
        success: true,
        state: "ready".to_owned(),
        message: format!(
            "adb at {path_str} reported {} device(s), {online} online.",
            devices.len()
        ),
        adb_path: path_str,
        devices,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_devices_output_and_skips_headers_and_notices() {
        let output = "* daemon not running; starting now at tcp:5037\r\n\
                      List of devices attached\r\n\
                      R5CT12345AB\tdevice usb:1-1 product:dm1qxxx model:SM_S911B device:dm1q transport_id:4\r\n\
                      192.168.1.50:5555 offline model:Old model:Pixel_9 transport_id:9\r\n\
                      \r\n\
                      brokenline\r\n";
        let devices = parse_adb_devices(output);
        assert_eq!(devices.len(), 2);
        assert!(devices[0].is_online());
        assert_eq!(devices[0].model, "SM S911B");
        assert_eq!(devices[0].product, "dm1qxxx");
        assert_eq!(devices[0].transport_id, "4");
        assert!(!devices[1].is_online());
        assert_eq!(devices[1].model, "Pixel 9");
        assert_eq!(devices[1].product, "");
        assert_eq!(devices[1].transport_id, "9");
    }

    #[test]
    fn resolves_adb_from_path_before_well_known_locations() {
        let home = Path::new("/Users/tester");
        let sdk = PathBuf::from("/Users/tester/Library/Android/sdk/platform-tools/adb");
        let found = resolve_adb_path_with("", Some(home), |p| p == sdk);
        assert_eq!(found, Some(sdk.clone()));

        let custom = if cfg!(windows) {
            "C:\\custom\\bin"
        } else {
            "/custom/bin"
        };
        let custom_adb = Path::new(custom).join("adb");
        let found = resolve_adb_path_with(custom, Some(home), |p| p == custom_adb || p == sdk);
        assert_eq!(found, Some(custom_adb));
    }
}
