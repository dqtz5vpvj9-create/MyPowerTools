//! macOS `launchd` agent registration, service management, and startup ownership checks.
//!
//! Direct port of `src/MyPowerTools.Platform.Mac/MacLaunchdServices.cs` and
//! `src/MyPowerTools.Platform.Abstractions/MacHostStartup.cs`.
//!
//! All filesystem and `launchctl` operations accept explicit directories and an injectable
//! [`LaunchctlRunner`] so tests run hermetically inside temporary directories and never
//! touch the user's real `~/Library/LaunchAgents` or `launchd` domain.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{MacError, OperationResult, ServiceStatus};

/// Output from invoking `/bin/launchctl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchctlOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl LaunchctlOutput {
    pub fn message(&self) -> String {
        let out = self.stdout.trim();
        let err = self.stderr.trim();
        match (out.is_empty(), err.is_empty()) {
            (false, false) => format!("{out} {err}"),
            (false, true) => out.to_owned(),
            (true, false) => err.to_owned(),
            (true, true) => format!("launchctl exited with code {}.", self.exit_code),
        }
    }
}

/// Runner abstraction for `/bin/launchctl` and effective UID discovery.
pub trait LaunchctlRunner {
    fn uid(&self) -> Result<u32, MacError>;
    fn run(&self, args: &[&str]) -> Result<LaunchctlOutput, MacError>;
}

/// Structured specification for a `launchd` user agent plist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchdAgentSpec {
    pub label: String,
    pub program_arguments: Vec<String>,
    pub working_directory: Option<String>,
    pub run_at_load: bool,
    pub keep_alive: bool,
    pub process_type: String,
    pub environment: BTreeMap<String, String>,
}

impl LaunchdAgentSpec {
    /// Builds a direct-argv agent plist specification (preferred; avoids shell quoting hazards).
    pub fn for_binary(
        label: impl Into<String>,
        executable: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        let mut program_arguments = Vec::with_capacity(1 + args.len());
        program_arguments.push(executable.into());
        program_arguments.extend(args);
        Self {
            label: label.into(),
            program_arguments,
            working_directory: None,
            run_at_load: true,
            keep_alive: false,
            process_type: "Interactive".to_owned(),
            environment: BTreeMap::new(),
        }
    }

    /// Builds a legacy shell-command agent plist matching `LaunchdSupport.CreateCommandPlist`.
    pub fn for_shell_command(
        label: impl Into<String>,
        command: impl Into<String>,
        run_at_load: bool,
    ) -> Self {
        Self {
            label: label.into(),
            program_arguments: vec!["/bin/zsh".to_owned(), "-lc".to_owned(), command.into()],
            working_directory: None,
            run_at_load,
            keep_alive: false,
            process_type: "Interactive".to_owned(),
            environment: BTreeMap::new(),
        }
    }
}

/// Validates a `launchd` label (non-empty, `<= 180` chars, `[A-Za-z0-9._-]`).
pub fn validate_label(label: &str) -> Result<(), MacError> {
    if label.trim().is_empty()
        || label.len() > 180
        || !label
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        return Err(MacError::Validation(
            "launchd labels may contain letters, digits, dot, dash, and underscore.".to_owned(),
        ));
    }
    Ok(())
}

/// Returns the autostart agent label `com.mypowertools.autostart.<id>`.
pub fn autostart_label(id: &str) -> Result<String, MacError> {
    validate_label(id)?;
    Ok(format!("com.mypowertools.autostart.{id}"))
}

/// Returns the `launchd` GUI domain string (`gui/<uid>`).
pub fn gui_domain(uid: u32) -> String {
    format!("gui/{uid}")
}

/// Returns the `launchd` service target (`gui/<uid>/<label>`).
pub fn service_target(uid: u32, label: &str) -> String {
    format!("gui/{uid}/{label}")
}

/// Returns `<launch_agents_dir>/<label>.plist` after validating the label.
pub fn agent_plist_path(launch_agents_dir: &Path, label: &str) -> Result<PathBuf, MacError> {
    validate_label(label)?;
    Ok(launch_agents_dir.join(format!("{label}.plist")))
}

/// Escapes XML special characters (matching C# `SecurityElement.Escape`).
pub fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Renders a valid XML property list for a shell command (parity with `CreateCommandPlist`).
pub fn render_command_plist(
    label: &str,
    command: &str,
    run_at_load: bool,
) -> Result<String, MacError> {
    validate_label(label)?;
    if command.trim().is_empty() {
        return Err(MacError::Validation(
            "launchd command is required.".to_owned(),
        ));
    }
    let spec = LaunchdAgentSpec::for_shell_command(label, command, run_at_load);
    render_agent_plist(&spec)
}

/// Renders a valid XML property list for a [`LaunchdAgentSpec`].
pub fn render_agent_plist(spec: &LaunchdAgentSpec) -> Result<String, MacError> {
    validate_label(&spec.label)?;
    if spec.program_arguments.is_empty() || spec.program_arguments[0].trim().is_empty() {
        return Err(MacError::Validation(
            "launchd ProgramArguments must contain at least one executable.".to_owned(),
        ));
    }

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    xml.push_str("<plist version=\"1.0\">\n");
    xml.push_str("<dict>\n");
    xml.push_str(&format!(
        "  <key>Label</key><string>{}</string>\n",
        escape_xml(&spec.label)
    ));
    xml.push_str("  <key>ProgramArguments</key>\n  <array>");
    for arg in &spec.program_arguments {
        xml.push_str(&format!("<string>{}</string>", escape_xml(arg)));
    }
    xml.push_str("</array>\n");
    if let Some(dir) = spec.working_directory.as_deref()
        && !dir.is_empty()
    {
        xml.push_str(&format!(
            "  <key>WorkingDirectory</key><string>{}</string>\n",
            escape_xml(dir)
        ));
    }
    xml.push_str(&format!(
        "  <key>RunAtLoad</key><{}/>\n",
        if spec.run_at_load { "true" } else { "false" }
    ));
    if spec.keep_alive {
        xml.push_str("  <key>KeepAlive</key><true/>\n");
    }
    if !spec.environment.is_empty() {
        xml.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        for (k, v) in &spec.environment {
            xml.push_str(&format!(
                "    <key>{}</key><string>{}</string>\n",
                escape_xml(k),
                escape_xml(v)
            ));
        }
        xml.push_str("  </dict>\n");
    }
    xml.push_str(&format!(
        "  <key>ProcessType</key><string>{}</string>\n",
        escape_xml(&spec.process_type)
    ));
    xml.push_str("</dict>\n</plist>\n");
    Ok(xml)
}

/// Atomically writes `contents` to `target` via a sibling `.tmp` file with `sync_all` + rename.
/// Removes the temporary file if writing, syncing, or renaming fails.
pub fn write_plist_atomic(target: &Path, contents: &str) -> Result<(), MacError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        "{}.tmp",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("agent.plist")
    );
    let tmp_path = target.with_file_name(tmp_name);
    let result = (|| -> Result<(), MacError> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Per-user `launchd` autostart manager parameterized over directory and runner.
pub struct LaunchdAutostart<R: LaunchctlRunner> {
    launch_agents_dir: PathBuf,
    runner: R,
}

impl<R: LaunchctlRunner> LaunchdAutostart<R> {
    pub fn new(launch_agents_dir: PathBuf, runner: R) -> Self {
        Self {
            launch_agents_dir,
            runner,
        }
    }

    pub fn get(&self, id: &str) -> Result<ServiceStatus, MacError> {
        let label = autostart_label(id)?;
        let uid = self.runner.uid()?;
        let target = service_target(uid, &label);
        let result = self.runner.run(&["print", &target])?;
        let (state, detail) = if result.exit_code == 0 {
            ("enabled", result.stdout.trim().to_owned())
        } else {
            ("disabled", result.stderr.trim().to_owned())
        };
        Ok(ServiceStatus::new(id, state, detail))
    }

    pub fn enable_command(&self, id: &str, command: &str) -> Result<OperationResult, MacError> {
        let label = autostart_label(id)?;
        let plist = render_command_plist(&label, command, true)?;
        self.install_and_bootstrap(&label, &plist)
    }

    pub fn enable_spec(
        &self,
        id: &str,
        spec: &LaunchdAgentSpec,
    ) -> Result<OperationResult, MacError> {
        let expected_label = autostart_label(id)?;
        let mut normalized = spec.clone();
        normalized.label = expected_label.clone();
        let plist = render_agent_plist(&normalized)?;
        self.install_and_bootstrap(&expected_label, &plist)
    }

    fn install_and_bootstrap(&self, label: &str, plist: &str) -> Result<OperationResult, MacError> {
        let path = agent_plist_path(&self.launch_agents_dir, label)?;
        write_plist_atomic(&path, plist)?;
        let uid = self.runner.uid()?;
        let target = service_target(uid, label);
        let domain = gui_domain(uid);
        let path_str = path.display().to_string();

        let _ = self.runner.run(&["bootout", &target])?;
        let result = self.runner.run(&["bootstrap", &domain, &path_str])?;
        if result.exit_code == 0 {
            Ok(OperationResult::ok(
                "enabled",
                format!("launchd agent '{label}' enabled."),
            ))
        } else {
            Ok(OperationResult::fail("failed", result.message()))
        }
    }

    pub fn disable(&self, id: &str) -> Result<OperationResult, MacError> {
        let label = autostart_label(id)?;
        let uid = self.runner.uid()?;
        let target = service_target(uid, &label);
        let result = self.runner.run(&["bootout", &target])?;
        let path = agent_plist_path(&self.launch_agents_dir, &label)?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        if matches!(result.exit_code, 0 | 3) {
            Ok(OperationResult::ok(
                "disabled",
                format!("launchd agent '{label}' disabled."),
            ))
        } else {
            Ok(OperationResult::fail("failed", result.message()))
        }
    }
}

/// Per-user `launchd` service manager parameterized over directory and runner.
pub struct LaunchdServiceManager<R: LaunchctlRunner> {
    launch_agents_dir: PathBuf,
    runner: R,
}

impl<R: LaunchctlRunner> LaunchdServiceManager<R> {
    pub fn new(launch_agents_dir: PathBuf, runner: R) -> Self {
        Self {
            launch_agents_dir,
            runner,
        }
    }

    pub fn get_status(&self, service_name: &str) -> Result<ServiceStatus, MacError> {
        validate_label(service_name)?;
        let uid = self.runner.uid()?;
        let target = service_target(uid, service_name);
        let result = self.runner.run(&["print", &target])?;
        let state = if result.exit_code != 0 {
            "missing"
        } else if result
            .stdout
            .to_ascii_lowercase()
            .contains("state = running")
        {
            "running"
        } else {
            "loaded"
        };
        Ok(ServiceStatus::new(service_name, state, result.message()))
    }

    pub fn start(&self, service_name: &str) -> Result<OperationResult, MacError> {
        validate_label(service_name)?;
        let uid = self.runner.uid()?;
        let target = service_target(uid, service_name);
        let loaded = self.runner.run(&["print", &target])?;
        if loaded.exit_code != 0 {
            let path = agent_plist_path(&self.launch_agents_dir, service_name)?;
            if path.is_file() {
                let domain = gui_domain(uid);
                let path_str = path.display().to_string();
                let _ = self.runner.run(&["bootstrap", &domain, &path_str])?;
            }
        }
        let result = self.runner.run(&["kickstart", "-k", &target])?;
        if result.exit_code == 0 {
            Ok(OperationResult::ok(
                "started",
                format!("launchd service '{service_name}' started."),
            ))
        } else {
            Ok(OperationResult::fail("failed", result.message()))
        }
    }

    pub fn stop(&self, service_name: &str) -> Result<OperationResult, MacError> {
        validate_label(service_name)?;
        let uid = self.runner.uid()?;
        let target = service_target(uid, service_name);
        // Installed agents carry KeepAlive, so bootout removes them from the GUI domain while
        // keeping the plist on disk for next login.
        let result = self.runner.run(&["bootout", &target])?;
        if matches!(result.exit_code, 0 | 3) {
            Ok(OperationResult::ok(
                "stopped",
                format!("launchd service '{service_name}' stopped."),
            ))
        } else {
            Ok(OperationResult::fail("failed", result.message()))
        }
    }
}

/// Returns whether the installed bundle delegates service unit management to Runner.
pub fn runner_hosts_services(application_root: &Path) -> bool {
    application_root
        .join("ServiceUnits")
        .join("runner-hosted")
        .is_file()
}

/// Returns whether the helper launch should append `--deploy-root <root>/ServiceUnits`.
pub fn should_use_bundled_units(program: &Path, application_root: &Path) -> bool {
    let is_manager = program
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "MyPowerTools.ServiceManager");
    is_manager && application_root.join("ServiceUnits").join("units").is_dir()
}

/// Maps a helper executable and arguments to its default launchd label, if non-isolated.
pub fn host_agent_label(program: &Path, args: &[String]) -> Option<&'static str> {
    if args
        .iter()
        .any(|a| a == "--endpoint-address" || a == "--instance-name")
    {
        return None;
    }
    match program.file_name().and_then(|n| n.to_str()) {
        Some("MyPowerTools.Runner") => Some("com.mypowertools.runner"),
        Some("MyPowerTools.ServiceManager") => Some("com.mypowertools.servicemanager"),
        _ => None,
    }
}

/// Checks whether `launchctl print` output matches the given helper invocation.
///
/// Mirrors `MacHostStartup.MatchesJob` so callers avoid spawning a competing helper while
/// `RunAtLoad` + `KeepAlive` jobs are still queued during login.
pub fn matches_launchd_job(
    program: &Path,
    args: &[String],
    working_dir: &str,
    launchctl_output: &str,
) -> bool {
    if host_agent_label(program, args).is_none() {
        return false;
    }
    let program_str = program.to_string_lossy();
    let lines: Vec<&str> = launchctl_output.lines().map(str::trim).collect();
    let Some(first) = lines.iter().position(|line| *line == "arguments = {") else {
        return false;
    };
    let Some(end_rel) = lines[first + 1..].iter().position(|line| *line == "}") else {
        return false;
    };
    let end = first + 1 + end_rel;
    if end <= first + 1 || lines[first + 1] != program_str.as_ref() {
        return false;
    }
    if let Some(prog_line) = lines.iter().find(|l| l.starts_with("program = "))
        && *prog_line != format!("program = {program_str}")
    {
        return false;
    }

    let mut expected: Vec<&str> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--install-root" && i + 1 < args.len() && args[i + 1] == working_dir {
            i += 2;
            continue;
        }
        expected.push(args[i].as_str());
        i += 1;
    }

    let has_data_root = expected.contains(&"--data-root");
    let has_catalog = expected.contains(&"--deploy-root") || expected.contains(&"--modules");
    has_data_root && has_catalog && lines[first + 2..end] == expected[..]
}

/// Returns whether the helper invocation is already owned by a matching `launchd` job.
///
/// Direct parity helper for `MacHostStartup.OwnedByLaunchdAsync`, parameterized over
/// [`LaunchctlRunner`] so callers and tests stay deterministic and side-effect free.
pub fn owned_by_launchd_with<R: LaunchctlRunner>(
    program: &Path,
    args: &[String],
    working_dir: &str,
    runner: &R,
) -> bool {
    let Some(label) = host_agent_label(program, args) else {
        return false;
    };
    let Ok(uid) = runner.uid() else {
        return false;
    };
    let target = service_target(uid, label);
    let Ok(output) = runner.run(&["print", &target]) else {
        return false;
    };
    output.exit_code == 0 && matches_launchd_job(program, args, working_dir, &output.stdout)
}

/// Live macOS `launchctl` runner executing `/bin/launchctl`.
#[cfg(target_os = "macos")]
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemLaunchctlRunner;

#[cfg(target_os = "macos")]
impl LaunchctlRunner for SystemLaunchctlRunner {
    fn uid(&self) -> Result<u32, MacError> {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: `geteuid` takes no arguments and always succeeds on Darwin.
        Ok(unsafe { geteuid() })
    }

    fn run(&self, args: &[&str]) -> Result<LaunchctlOutput, MacError> {
        use std::process::{Command, Stdio};

        let output = Command::new("/bin/launchctl")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()?;
        Ok(LaunchctlOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Returns the user's real `~/Library/LaunchAgents` path (never called by unit tests).
pub fn default_launch_agents_dir() -> Result<PathBuf, MacError> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| MacError::Io("HOME environment variable is not set.".to_owned()))?;
    Ok(home.join("Library").join("LaunchAgents"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct FakeLaunchctl {
        uid: u32,
        calls: RefCell<Vec<Vec<String>>>,
        responses: RefCell<Vec<LaunchctlOutput>>,
    }

    impl FakeLaunchctl {
        fn new(responses: Vec<LaunchctlOutput>) -> Self {
            Self {
                uid: 501,
                calls: RefCell::new(Vec::new()),
                responses: RefCell::new(responses),
            }
        }
    }

    impl LaunchctlRunner for FakeLaunchctl {
        fn uid(&self) -> Result<u32, MacError> {
            Ok(self.uid)
        }
        fn run(&self, args: &[&str]) -> Result<LaunchctlOutput, MacError> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            let mut resps = self.responses.borrow_mut();
            if resps.is_empty() {
                Ok(LaunchctlOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            } else {
                Ok(resps.remove(0))
            }
        }
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_labels_and_escapes_plist_xml() {
        assert!(validate_label("com.mypowertools.runner_1-test").is_ok());
        assert!(validate_label("").is_err());
        assert!(validate_label("bad/label").is_err());
        assert!(validate_label(&"a".repeat(181)).is_err());

        let plist = render_command_plist(
            "com.mypowertools.autostart.app",
            "/opt/app --name \"A&B\" <x> 'y'",
            true,
        )
        .unwrap();
        assert!(plist.contains("&quot;A&amp;B&quot; &lt;x&gt; &apos;y&apos;"));
        assert!(plist.contains("<key>RunAtLoad</key><true/>"));
        assert!(plist.contains("<string>/bin/zsh</string><string>-lc</string>"));
    }

    #[test]
    fn autostart_enable_writes_atomic_plist_and_disable_cleans_up() {
        let dir = temp_dir("mpt-macos-launchd");
        let runner = FakeLaunchctl::new(vec![
            LaunchctlOutput {
                exit_code: 3,
                stdout: String::new(),
                stderr: String::new(),
            }, // bootout
            LaunchctlOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }, // bootstrap
            LaunchctlOutput {
                exit_code: 0,
                stdout: "state = running".into(),
                stderr: String::new(),
            }, // print
            LaunchctlOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }, // disable bootout
        ]);
        let autostart = LaunchdAutostart::new(dir.clone(), runner);

        let enabled = autostart
            .enable_command(
                "runner",
                "/Applications/MyPowerTools.app/Contents/MacOS/mpt",
            )
            .unwrap();
        assert!(enabled.success);
        assert_eq!(enabled.state, "enabled");

        let plist_path = dir.join("com.mypowertools.autostart.runner.plist");
        assert!(plist_path.is_file());
        assert!(
            !dir.join("com.mypowertools.autostart.runner.plist.tmp")
                .exists()
        );

        let status = autostart.get("runner").unwrap();
        assert_eq!(status.state, "enabled");

        let disabled = autostart.disable("runner").unwrap();
        assert!(disabled.success);
        assert_eq!(disabled.state, "disabled");
        assert!(!plist_path.exists());

        let calls = autostart.runner.calls.borrow();
        assert_eq!(
            calls[0],
            vec!["bootout", "gui/501/com.mypowertools.autostart.runner"]
        );
        assert_eq!(calls[1][0], "bootstrap");
        assert_eq!(calls[1][1], "gui/501");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_manager_bootstraps_from_plist_before_kickstart_and_stops_with_bootout() {
        let dir = temp_dir("mpt-macos-svc");
        let plist_path = dir.join("com.mypowertools.runner.plist");
        fs::write(&plist_path, "<plist/>").unwrap();

        let runner = FakeLaunchctl::new(vec![
            LaunchctlOutput {
                exit_code: 113,
                stdout: String::new(),
                stderr: "Could not find service".into(),
            }, // print
            LaunchctlOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }, // bootstrap
            LaunchctlOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }, // kickstart
            LaunchctlOutput {
                exit_code: 0,
                stdout: "state = running\n".into(),
                stderr: String::new(),
            }, // status running
            LaunchctlOutput {
                exit_code: 3,
                stdout: String::new(),
                stderr: String::new(),
            }, // stop bootout code 3
        ]);
        let mgr = LaunchdServiceManager::new(dir.clone(), runner);
        assert!(mgr.start("com.mypowertools.runner").unwrap().success);
        assert_eq!(
            mgr.get_status("com.mypowertools.runner").unwrap().state,
            "running"
        );
        assert!(mgr.stop("com.mypowertools.runner").unwrap().success);
        assert!(plist_path.is_file()); // stop keeps plist for next login

        let calls = mgr.runner.calls.borrow();
        assert_eq!(calls[1][0], "bootstrap");
        assert_eq!(
            calls[2],
            vec!["kickstart", "-k", "gui/501/com.mypowertools.runner"]
        );
        assert_eq!(calls[4], vec!["bootout", "gui/501/com.mypowertools.runner"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn matches_launchd_job_and_runner_hosted_marker() {
        let root = temp_dir("mpt-macos-host-startup");
        let units = root.join("ServiceUnits");
        fs::create_dir_all(units.join("units")).unwrap();
        assert!(!runner_hosts_services(&root));
        fs::write(units.join("runner-hosted"), "1").unwrap();
        assert!(runner_hosts_services(&root));
        assert!(should_use_bundled_units(
            Path::new("/Apps/MyPowerTools.ServiceManager"),
            &root
        ));
        let _ = fs::remove_dir_all(&root);

        let app_root = "/Applications/My Power Tools.app/Contents/MacOS";
        let data = "/Users/example/Library/Application Support/MyPowerTools";
        let file_str = format!(
            "{app_root}/Helpers/MyPowerTools ServiceManager.app/Contents/MacOS/MyPowerTools.ServiceManager"
        );
        let file = Path::new(&file_str);
        let args = vec![
            "--data-root".to_owned(),
            data.to_owned(),
            "--deploy-root".to_owned(),
            format!("{app_root}/ServiceUnits"),
            "--install-root".to_owned(),
            app_root.to_owned(),
        ];
        let job = format!(
            "state = not running\n\tprogram = {file_str}\n\targuments = {{\n\t\t{file_str}\n\t\t--data-root\n\t\t{data}\n\t\t--deploy-root\n\t\t{app_root}/ServiceUnits\n\t}}\n\truns = 0"
        );
        assert_eq!(
            host_agent_label(file, &args),
            Some("com.mypowertools.servicemanager")
        );
        assert!(matches_launchd_job(file, &args, app_root, &job));
        assert!(matches_launchd_job(
            file,
            &args,
            app_root,
            &job.replace("not running", "xpcproxy")
        ));
        assert!(!matches_launchd_job(
            file,
            &args,
            app_root,
            &job.replace(data, &format!("{data}-test"))
        ));
        assert!(!matches_launchd_job(
            file,
            &args,
            app_root,
            &job.replace("program = ", "program = /other")
        ));

        let mut isolated = args.clone();
        isolated.push("--endpoint-address".to_owned());
        isolated.push("/tmp/isolated.sock".to_owned());
        assert_eq!(host_agent_label(file, &isolated), None);
        assert!(!matches_launchd_job(file, &isolated, app_root, &job));
    }

    #[test]
    fn owned_by_launchd_queries_print_only_for_non_isolated_helpers() {
        let app_root = "/Applications/My Power Tools.app/Contents/MacOS";
        let data = "/Users/example/Library/Application Support/MyPowerTools";
        let file_str = format!(
            "{app_root}/Helpers/MyPowerTools Runner.app/Contents/MacOS/MyPowerTools.Runner"
        );
        let file = Path::new(&file_str);
        let args = vec![
            "--modules".to_owned(),
            format!("{app_root}/modules"),
            "--data-root".to_owned(),
            data.to_owned(),
        ];
        let matching_job = format!(
            "state = xpcproxy\n\tprogram = {file_str}\n\targuments = {{\n\t\t{file_str}\n\t\t--modules\n\t\t{app_root}/modules\n\t\t--data-root\n\t\t{data}\n\t}}\n\truns = 0"
        );

        let runner = FakeLaunchctl::new(vec![
            LaunchctlOutput {
                exit_code: 0,
                stdout: matching_job.clone(),
                stderr: String::new(),
            },
            LaunchctlOutput {
                exit_code: 113,
                stdout: matching_job.clone(),
                stderr: "Could not find service".into(),
            },
            LaunchctlOutput {
                exit_code: 0,
                stdout: matching_job.replace(data, "/other/data"),
                stderr: String::new(),
            },
        ]);
        assert!(owned_by_launchd_with(file, &args, app_root, &runner));
        assert!(!owned_by_launchd_with(file, &args, app_root, &runner));
        assert!(!owned_by_launchd_with(file, &args, app_root, &runner));

        let mut isolated = args.clone();
        isolated.push("--instance-name".to_owned());
        isolated.push("dev".to_owned());
        assert!(!owned_by_launchd_with(file, &isolated, app_root, &runner));

        assert!(!owned_by_launchd_with(
            Path::new("/usr/bin/true"),
            &args,
            app_root,
            &runner
        ));

        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], vec!["print", "gui/501/com.mypowertools.runner"]);
    }

    #[test]
    fn write_plist_atomic_cleans_up_temp_file_on_failure() {
        let dir = temp_dir("mpt-macos-atomic-fail");
        // Target is an existing directory, so `rename(tmp, target)` fails.
        let target = dir.join("existing-dir.plist");
        fs::create_dir(&target).unwrap();
        let tmp = dir.join("existing-dir.plist.tmp");
        assert!(write_plist_atomic(&target, "<plist/>").is_err());
        assert!(!tmp.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
