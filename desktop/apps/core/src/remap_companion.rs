//! Supervised companion runner for the unprivileged Windows `mpt-remap.exe` helper.
//!
//! Lifecycle boundaries:
//! - Runs on Windows for any valid local installation directory containing `mpt-core.exe`
//!   and sibling `mpt-remap.exe`, with any valid local `MPT_DATA_ROOT` (installed, portable,
//!   or custom data root).
//! - Launches only the verified regular sibling binary `<install_dir>\mpt-remap.exe` via
//!   `tokio::process::Command` as the ordinary current user with `--data-root <data_root>`,
//!   `CREATE_NO_WINDOW`, null stdio, and no shell.
//! - Starts the helper whenever the user has opted into `"enabled": true` in
//!   `<data_root>\state\tools\ime-manager\win-space-shift.json` (matching
//!   `desktop/apps/remap/src/config.rs` via `mpt_remap::is_win_space_shift_enabled_under`).
//! - Never installs scheduled tasks, elevates, or modifies config files.
//! - Caches file mtime/size metadata so idle ticks perform no file content reads.

use std::path::PathBuf;

use tokio_util::sync::CancellationToken;

/// Supervises the unprivileged Windows `mpt-remap.exe` companion helper until `cancel` fires.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) async fn supervise(root: PathBuf, cancel: CancellationToken) {
    #[cfg(windows)]
    {
        windows_entry::supervise(root, cancel).await;
    }
    #[cfg(not(windows))]
    {
        let _ = (root, cancel);
    }
}

#[cfg(any(windows, test))]
mod inner {
    use std::fs::{self, Metadata};
    use std::future::Future;
    use std::io;
    #[cfg(test)]
    use std::io::Read;
    use std::path::{Component, Path, PathBuf};
    use std::pin::Pin;
    use std::time::{Duration, SystemTime};

    #[cfg(test)]
    use serde_json::Value;
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

    pub(super) const CORE_EXE_NAME: &str = "mpt-core.exe";
    pub(super) const HELPER_EXE_NAME: &str = "mpt-remap.exe";
    pub(super) const CONFIG_REL_SEGMENTS: &[&str] =
        &["state", "tools", "ime-manager", "win-space-shift.json"];
    pub(super) const MAX_CONFIG_BYTES: u64 = 64 * 1024;

    #[cfg(windows)]
    pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    #[cfg(windows)]
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    #[cfg(all(windows, test))]
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    pub(super) const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);
    pub(super) const DEFAULT_GRACE_TIMEOUT: Duration = Duration::from_millis(500);
    pub(super) const DEFAULT_KILL_TIMEOUT: Duration = Duration::from_secs(2);
    pub(super) const DEFAULT_STABLE_RESET: Duration = Duration::from_secs(30);
    pub(super) const DEFAULT_RETRY_BACKOFFS: &[Duration] = &[
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(30),
    ];

    pub(super) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct SupervisorConfig {
        pub(super) poll_interval: Duration,
        pub(super) grace_timeout: Duration,
        pub(super) kill_timeout: Duration,
        pub(super) stable_reset: Duration,
        pub(super) retry_backoffs: &'static [Duration],
    }

    impl Default for SupervisorConfig {
        fn default() -> Self {
            Self {
                poll_interval: DEFAULT_POLL_INTERVAL,
                grace_timeout: DEFAULT_GRACE_TIMEOUT,
                kill_timeout: DEFAULT_KILL_TIMEOUT,
                stable_reset: DEFAULT_STABLE_RESET,
                retry_backoffs: DEFAULT_RETRY_BACKOFFS,
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct CompanionLayout {
        pub(super) install_dir: PathBuf,
        pub(super) core_exe: PathBuf,
        pub(super) helper_exe: PathBuf,
        pub(super) data_root: PathBuf,
        pub(super) config_path: PathBuf,
    }

    impl CompanionLayout {
        pub(super) fn from_install_and_data(install_dir: PathBuf, data_root: PathBuf) -> Self {
            let core_exe = install_dir.join(CORE_EXE_NAME);
            let helper_exe = install_dir.join(HELPER_EXE_NAME);
            let mut config_path = data_root.clone();
            for segment in CONFIG_REL_SEGMENTS {
                config_path.push(segment);
            }

            Self {
                install_dir,
                core_exe,
                helper_exe,
                data_root,
                config_path,
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum StopReason {
        ToggleDisabled,
        HelperUnavailable,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum CompanionDecision {
        Run {
            helper_exe: PathBuf,
            data_root: PathBuf,
        },
        Stop(StopReason),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ExpectedLeaf {
        File,
        Dir,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct FileStamp {
        len: u64,
        modified: Option<SystemTime>,
        #[cfg(windows)]
        attributes: u32,
        #[cfg(windows)]
        created: Option<SystemTime>,
        #[cfg(unix)]
        dev_ino: (u64, u64),
    }

    impl FileStamp {
        fn from_metadata(meta: &Metadata) -> Self {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                Self {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    attributes: meta.file_attributes(),
                    created: meta.created().ok(),
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                Self {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    dev_ino: (meta.dev(), meta.ino()),
                }
            }
            #[cfg(not(any(windows, unix)))]
            {
                Self {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                }
            }
        }
    }

    #[derive(Debug, Default)]
    struct ConfigCache {
        last_stamp: Option<FileStamp>,
        last_enabled: Option<bool>,
    }

    impl ConfigCache {
        fn clear(&mut self) {
            self.last_stamp = None;
            self.last_enabled = None;
        }

        fn is_enabled(
            &mut self,
            layout: &CompanionLayout,
            check_above_roots: bool,
            read_toggle: impl FnOnce(&Path, &Path) -> bool,
        ) -> bool {
            if !is_valid_dir(&layout.data_root, &layout.data_root, check_above_roots) {
                self.clear();
                return false;
            }
            let Some(meta) = inspect_regular_file(
                &layout.data_root,
                &layout.config_path,
                check_above_roots,
                1,
                MAX_CONFIG_BYTES,
            ) else {
                self.clear();
                return false;
            };
            let stamp = FileStamp::from_metadata(&meta);
            if stamp.modified.is_some()
                && self.last_stamp == Some(stamp)
                && let Some(cached) = self.last_enabled
            {
                return cached;
            }
            let enabled = read_toggle(&layout.data_root, &layout.config_path);
            if stamp.modified.is_some() {
                self.last_stamp = Some(stamp);
                self.last_enabled = Some(enabled);
            } else {
                self.clear();
            }
            enabled
        }
    }

    #[derive(Debug)]
    pub(super) struct CompanionEvaluator {
        layout: CompanionLayout,
        check_above_roots: bool,
        config_cache: ConfigCache,
        #[cfg(test)]
        pub(super) toggle_reads: u64,
    }

    impl CompanionEvaluator {
        pub(super) fn new(layout: CompanionLayout, check_above_roots: bool) -> Self {
            Self {
                layout,
                check_above_roots,
                config_cache: ConfigCache::default(),
                #[cfg(test)]
                toggle_reads: 0,
            }
        }

        pub(super) fn verify_core_exe(&self) -> bool {
            if !is_valid_dir(
                &self.layout.install_dir,
                &self.layout.install_dir,
                self.check_above_roots,
            ) {
                return false;
            }
            inspect_regular_file(
                &self.layout.install_dir,
                &self.layout.core_exe,
                self.check_above_roots,
                1,
                u64::MAX,
            )
            .is_some()
        }

        #[cfg(windows)]
        pub(super) fn evaluate(&mut self) -> CompanionDecision {
            self.evaluate_with(read_toggle_enabled_windows)
        }

        pub(super) fn evaluate_with(
            &mut self,
            mut read_toggle: impl FnMut(&Path, &Path) -> bool,
        ) -> CompanionDecision {
            let toggle_enabled = self.config_cache.is_enabled(
                &self.layout,
                self.check_above_roots,
                |data_root, config_path| {
                    #[cfg(test)]
                    {
                        self.toggle_reads += 1;
                    }
                    read_toggle(data_root, config_path)
                },
            );
            if !toggle_enabled {
                return CompanionDecision::Stop(StopReason::ToggleDisabled);
            }

            if !is_valid_dir(
                &self.layout.install_dir,
                &self.layout.install_dir,
                self.check_above_roots,
            ) || inspect_regular_file(
                &self.layout.install_dir,
                &self.layout.helper_exe,
                self.check_above_roots,
                1,
                u64::MAX,
            )
            .is_none()
            {
                return CompanionDecision::Stop(StopReason::HelperUnavailable);
            }

            CompanionDecision::Run {
                helper_exe: self.layout.helper_exe.clone(),
                data_root: self.layout.data_root.clone(),
            }
        }
    }

    /// Validates that `current_exe` is a local absolute path ending in `mpt-core.exe`
    /// and `requested_root` is a valid local absolute directory, supporting standard,
    /// portable, and custom `MPT_DATA_ROOT` installations while rejecting UNC paths,
    /// device paths, relative paths, traversal segments, and control characters.
    pub(super) fn validate_windows_invocation(
        current_exe: &str,
        requested_root: &str,
    ) -> Option<CompanionLayout> {
        let norm_exe = normalize_windows_abs_path(current_exe, false)?;
        let norm_root = normalize_windows_abs_path(requested_root, true)?;

        let (install_dir, file_name) = norm_exe.rsplit_once('\\')?;
        if !file_name.eq_ignore_ascii_case(CORE_EXE_NAME) || install_dir.len() < 2 {
            return None;
        }
        let install_dir = if install_dir.len() == 2 && install_dir.ends_with(':') {
            format!("{install_dir}\\")
        } else {
            install_dir.to_owned()
        };

        Some(CompanionLayout::from_install_and_data(
            PathBuf::from(install_dir),
            PathBuf::from(norm_root),
        ))
    }

    fn normalize_windows_abs_path(raw: &str, allow_trailing_sep: bool) -> Option<String> {
        if raw.is_empty() || raw.chars().any(char::is_control) {
            return None;
        }
        let mut normalized = raw.replace('/', "\\");
        if normalized.starts_with(r"\\?\UNC\") || normalized.starts_with(r"\\.\") {
            return None;
        }
        if let Some(stripped) = normalized.strip_prefix(r"\\?\") {
            normalized = stripped.to_owned();
        }
        if allow_trailing_sep && normalized.len() > 3 && normalized.ends_with('\\') {
            normalized.pop();
        }
        let bytes = normalized.as_bytes();
        if bytes.len() <= 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || bytes[2] != b'\\'
        {
            return None;
        }
        let rest = &normalized[3..];
        for segment in rest.split('\\') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return None;
            }
            if segment.ends_with(' ') || segment.ends_with('.') {
                return None;
            }
            if segment
                .chars()
                .any(|ch| matches!(ch, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            {
                return None;
            }
        }
        Some(normalized)
    }

    fn metadata_is_reparse_point(meta: &Metadata) -> bool {
        if meta.file_type().is_symlink() {
            return true;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn matches_leaf(meta: &Metadata, expected: ExpectedLeaf) -> bool {
        !metadata_is_reparse_point(meta)
            && match expected {
                ExpectedLeaf::File => meta.is_file(),
                ExpectedLeaf::Dir => meta.is_dir(),
            }
    }

    fn is_valid_dir(base: &Path, target: &Path, check_above_roots: bool) -> bool {
        if check_above_roots {
            path_is_within(base, target) && inspect_from_root(target, ExpectedLeaf::Dir).is_some()
        } else {
            inspect_within(base, target, ExpectedLeaf::Dir).is_some()
        }
    }

    fn inspect_regular_file(
        base: &Path,
        target: &Path,
        check_above_roots: bool,
        min_len: u64,
        max_len: u64,
    ) -> Option<Metadata> {
        let meta = if check_above_roots {
            if !path_is_within(base, target) {
                return None;
            }
            inspect_from_root(target, ExpectedLeaf::File)?
        } else {
            inspect_within(base, target, ExpectedLeaf::File)?
        };
        if meta.len() < min_len || meta.len() > max_len {
            return None;
        }
        Some(meta)
    }

    fn path_is_within(base: &Path, target: &Path) -> bool {
        relative_normal_segments(base, target).is_some()
    }

    fn relative_normal_segments<'a>(
        base: &Path,
        target: &'a Path,
    ) -> Option<Vec<&'a std::ffi::OsStr>> {
        let base_parts: Vec<Component<'_>> = base.components().collect();
        let target_parts: Vec<Component<'a>> = target.components().collect();
        if target_parts.len() < base_parts.len() {
            return None;
        }
        for (a, b) in base_parts.iter().zip(target_parts.iter()) {
            let eq = if cfg!(windows) {
                a.as_os_str().to_string_lossy().to_lowercase()
                    == b.as_os_str().to_string_lossy().to_lowercase()
            } else {
                a == b
            };
            if !eq {
                return None;
            }
        }
        let mut segments = Vec::with_capacity(target_parts.len() - base_parts.len());
        for part in &target_parts[base_parts.len()..] {
            match part {
                Component::Normal(seg) => segments.push(*seg),
                _ => return None,
            }
        }
        Some(segments)
    }

    fn inspect_within(base: &Path, target: &Path, expected: ExpectedLeaf) -> Option<Metadata> {
        let segments = relative_normal_segments(base, target)?;
        let base_meta = fs::symlink_metadata(base).ok()?;
        if segments.is_empty() {
            return matches_leaf(&base_meta, expected).then_some(base_meta);
        }
        if !matches_leaf(&base_meta, ExpectedLeaf::Dir) {
            return None;
        }
        let mut current = base.to_path_buf();
        let last_idx = segments.len() - 1;
        for (idx, segment) in segments.into_iter().enumerate() {
            current.push(segment);
            let meta = fs::symlink_metadata(&current).ok()?;
            let leaf_kind = if idx == last_idx {
                expected
            } else {
                ExpectedLeaf::Dir
            };
            if !matches_leaf(&meta, leaf_kind) {
                return None;
            }
            if idx == last_idx {
                return Some(meta);
            }
        }
        None
    }

    fn inspect_from_root(target: &Path, expected: ExpectedLeaf) -> Option<Metadata> {
        let components: Vec<Component<'_>> = target.components().collect();
        let mut current = PathBuf::new();
        let mut last_meta: Option<Metadata> = None;
        let last_idx = components.len().checked_sub(1)?;

        for (idx, component) in components.into_iter().enumerate() {
            match component {
                Component::Prefix(prefix) => {
                    // Never stat a bare drive prefix such as `C:` (cwd-relative on Windows).
                    current.push(prefix.as_os_str());
                    if idx == last_idx {
                        return None;
                    }
                    continue;
                }
                Component::RootDir => current.push(component.as_os_str()),
                Component::Normal(segment) => current.push(segment),
                Component::CurDir | Component::ParentDir => return None,
            }
            let meta = fs::symlink_metadata(&current).ok()?;
            let leaf_kind = if idx == last_idx {
                expected
            } else {
                ExpectedLeaf::Dir
            };
            if !matches_leaf(&meta, leaf_kind) {
                return None;
            }
            last_meta = Some(meta);
        }
        last_meta
    }

    #[cfg(windows)]
    pub(super) fn read_toggle_enabled_windows(data_root: &Path, config_path: &Path) -> bool {
        mpt_remap::is_win_space_shift_enabled_under(data_root, config_path)
    }

    #[cfg(test)]
    pub(super) fn read_enabled_file_local(config_path: &Path) -> bool {
        let Some(raw) = read_bounded_regular_file(config_path, MAX_CONFIG_BYTES) else {
            return false;
        };
        parse_enabled_json(&raw)
    }

    #[cfg(test)]
    pub(super) fn parse_enabled_json(raw: &str) -> bool {
        let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(map)) => matches!(map.get("enabled"), Some(Value::Bool(true))),
            _ => false,
        }
    }

    #[cfg(test)]
    fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<String> {
        let meta = fs::symlink_metadata(path).ok()?;
        if !matches_leaf(&meta, ExpectedLeaf::File) || meta.len() == 0 || meta.len() > max_bytes {
            return None;
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(path).ok()?;
        let handle_meta = file.metadata().ok()?;
        if !matches_leaf(&handle_meta, ExpectedLeaf::File)
            || handle_meta.len() == 0
            || handle_meta.len() > max_bytes
        {
            return None;
        }
        let mut contents = String::new();
        file.take(max_bytes + 1)
            .read_to_string(&mut contents)
            .ok()?;
        if contents.is_empty() || contents.len() as u64 > max_bytes {
            return None;
        }
        Some(contents)
    }

    pub(super) trait ManagedChild: Send {
        fn wait(&mut self) -> BoxFuture<'_, io::Result<Option<i32>>>;
        fn start_kill(&mut self) -> io::Result<()>;
    }

    pub(super) trait HelperLauncher: Send {
        fn spawn(
            &mut self,
            helper_exe: &Path,
            data_root: &Path,
        ) -> io::Result<Box<dyn ManagedChild>>;
    }

    pub(super) async fn supervise_with<P, F, L>(
        mut probe: P,
        mut launcher: L,
        config: SupervisorConfig,
        cancel: CancellationToken,
    ) where
        P: FnMut() -> F + Send,
        F: Future<Output = CompanionDecision> + Send,
        L: HelperLauncher + Send,
    {
        if cancel.is_cancelled() {
            return;
        }

        let mut child: Option<Box<dyn ManagedChild>> = None;
        let mut child_started_at: Option<Instant> = None;
        let mut retry_index: usize = 0;
        let mut next_spawn_at: Option<Instant> = None;

        loop {
            if cancel.is_cancelled() {
                break;
            }

            let decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                d = probe() => d,
            };

            if cancel.is_cancelled() {
                break;
            }

            match decision {
                CompanionDecision::Stop(reason) => {
                    next_spawn_at = None;
                    retry_index = 0;
                    if let Some(mut running) = child.take() {
                        child_started_at = None;
                        let graceful = matches!(reason, StopReason::ToggleDisabled);
                        stop_child(
                            &mut *running,
                            graceful,
                            config.grace_timeout,
                            config.kill_timeout,
                            &cancel,
                        )
                        .await;
                        tracing::info!(?reason, "stopped mpt-remap companion helper");
                    }
                }
                CompanionDecision::Run {
                    helper_exe,
                    data_root,
                } => {
                    if child.is_none() {
                        let now = Instant::now();
                        if next_spawn_at.is_none_or(|deadline| now >= deadline) {
                            match launcher.spawn(&helper_exe, &data_root) {
                                Ok(spawned) => {
                                    tracing::info!("started mpt-remap companion helper");
                                    child = Some(spawned);
                                    child_started_at = Some(Instant::now());
                                    next_spawn_at = None;
                                }
                                Err(err) => {
                                    let delay = backoff_delay(config.retry_backoffs, retry_index);
                                    retry_index = retry_index
                                        .saturating_add(1)
                                        .min(config.retry_backoffs.len().saturating_sub(1));
                                    next_spawn_at = Some(Instant::now() + delay);
                                    tracing::warn!(
                                        error = %err,
                                        retry_ms = delay.as_millis() as u64,
                                        "failed to start mpt-remap companion helper"
                                    );
                                }
                            }
                        }
                    }
                }
            }

            let poll_deadline = Instant::now() + config.poll_interval;
            let wake_at = match next_spawn_at {
                Some(retry_deadline) if child.is_none() => retry_deadline.min(poll_deadline),
                _ => poll_deadline,
            };

            let child_exited = if let Some(running) = child.as_mut() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    status = running.wait() => Some(status),
                    _ = tokio::time::sleep_until(wake_at) => None,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep_until(wake_at) => None,
                }
            };

            if let Some(exit_outcome) = child_exited {
                let mut ended = child.take();
                let uptime = child_started_at
                    .take()
                    .map(|started| started.elapsed())
                    .unwrap_or_default();
                match &exit_outcome {
                    Ok(code) => {
                        tracing::info!(
                            exit_code = ?code,
                            uptime_ms = uptime.as_millis() as u64,
                            "mpt-remap companion helper exited"
                        );
                    }
                    Err(err) => {
                        if let Some(c) = ended.as_mut() {
                            let _ = c.start_kill();
                        }
                        tracing::warn!(
                            error = %err,
                            "mpt-remap companion helper wait failed"
                        );
                    }
                }
                if uptime >= config.stable_reset {
                    retry_index = 0;
                }
                let delay = backoff_delay(config.retry_backoffs, retry_index);
                retry_index = retry_index
                    .saturating_add(1)
                    .min(config.retry_backoffs.len().saturating_sub(1));
                next_spawn_at = Some(Instant::now() + delay);
            }
        }

        if let Some(mut running) = child.take() {
            stop_child(
                &mut *running,
                false,
                config.grace_timeout,
                config.kill_timeout,
                &CancellationToken::new(),
            )
            .await;
            tracing::info!("stopped mpt-remap companion helper on shutdown");
        }
    }

    async fn stop_child(
        child: &mut dyn ManagedChild,
        graceful: bool,
        grace_timeout: Duration,
        kill_timeout: Duration,
        cancel: &CancellationToken,
    ) {
        if graceful && !grace_timeout.is_zero() && !cancel.is_cancelled() {
            let exited_gracefully = tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                res = tokio::time::timeout(grace_timeout, child.wait()) => matches!(res, Ok(Ok(_))),
            };
            if exited_gracefully {
                return;
            }
        }
        if let Err(err) = child.start_kill() {
            tracing::debug!(error = %err, "mpt-remap companion start_kill returned error");
        }
        let _ = tokio::time::timeout(kill_timeout, child.wait()).await;
    }

    fn backoff_delay(backoffs: &[Duration], index: usize) -> Duration {
        backoffs
            .get(index)
            .or_else(|| backoffs.last())
            .copied()
            .unwrap_or(Duration::from_secs(1))
    }
}

#[cfg(windows)]
mod windows_entry {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};

    use tokio::process::{Child, Command};
    use tokio_util::sync::CancellationToken;

    use super::inner::{
        BoxFuture, CREATE_NO_WINDOW, CompanionDecision, CompanionEvaluator, HelperLauncher,
        ManagedChild, StopReason, SupervisorConfig, supervise_with, validate_windows_invocation,
    };

    struct RealChild {
        child: Child,
    }

    impl ManagedChild for RealChild {
        fn wait(&mut self) -> BoxFuture<'_, io::Result<Option<i32>>> {
            Box::pin(async move { Ok(self.child.wait().await?.code()) })
        }

        fn start_kill(&mut self) -> io::Result<()> {
            self.child.start_kill()
        }
    }

    struct RealLauncher;

    impl HelperLauncher for RealLauncher {
        fn spawn(
            &mut self,
            helper_exe: &Path,
            data_root: &Path,
        ) -> io::Result<Box<dyn ManagedChild>> {
            let Some(install_dir) = helper_exe.parent() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "mpt-remap helper path has no parent directory",
                ));
            };
            let mut cmd = Command::new(helper_exe);
            cmd.arg("--data-root")
                .arg(data_root)
                .env_remove("MPT_DATA_ROOT")
                .current_dir(install_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .creation_flags(CREATE_NO_WINDOW);
            let child = cmd.spawn()?;
            Ok(Box::new(RealChild { child }))
        }
    }

    pub(super) async fn supervise(root: PathBuf, cancel: CancellationToken) {
        if cancel.is_cancelled() {
            return;
        }
        let Ok(current_exe) = std::env::current_exe() else {
            tracing::debug!("skipping mpt-remap companion: current_exe unavailable");
            return;
        };
        let Some(current_exe_str) = current_exe.to_str() else {
            tracing::debug!("skipping mpt-remap companion: current_exe is not UTF-8");
            return;
        };
        let Some(root_str) = root.to_str() else {
            tracing::debug!("skipping mpt-remap companion: data root is not UTF-8");
            return;
        };
        let Some(layout) = validate_windows_invocation(current_exe_str, root_str) else {
            tracing::debug!(
                "skipping mpt-remap companion: executable or data root path is invalid"
            );
            return;
        };

        let evaluator = CompanionEvaluator::new(layout, false);
        let verified =
            tokio::task::spawn_blocking(move || evaluator.verify_core_exe().then_some(evaluator))
                .await;
        let Ok(Some(evaluator)) = verified else {
            tracing::debug!(
                "skipping mpt-remap companion: current executable failed regular-file verification"
            );
            return;
        };

        let shared = Arc::new(Mutex::new(evaluator));
        supervise_with(
            move || {
                let shared = Arc::clone(&shared);
                async move {
                    tokio::task::spawn_blocking(move || match shared.lock() {
                        Ok(mut eval) => eval.evaluate(),
                        Err(_) => CompanionDecision::Stop(StopReason::HelperUnavailable),
                    })
                    .await
                    .unwrap_or(CompanionDecision::Stop(StopReason::HelperUnavailable))
                }
            },
            RealLauncher,
            SupervisorConfig::default(),
            cancel,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::{Notify, mpsc, watch};
    use tokio_util::sync::CancellationToken;

    use super::inner::{
        BoxFuture, CompanionDecision, CompanionEvaluator, CompanionLayout, HelperLauncher,
        MAX_CONFIG_BYTES, ManagedChild, StopReason, SupervisorConfig, parse_enabled_json,
        read_enabled_file_local, supervise_with, validate_windows_invocation,
    };

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum MockEvent {
        Spawned {
            id: usize,
            helper_exe: PathBuf,
            data_root: PathBuf,
        },
        Killed {
            id: usize,
        },
    }

    struct MockControl {
        exit_tx: watch::Sender<Option<Option<i32>>>,
    }

    struct MockChild {
        id: usize,
        exit_rx: watch::Receiver<Option<Option<i32>>>,
        exit_tx: watch::Sender<Option<Option<i32>>>,
        events_tx: mpsc::UnboundedSender<MockEvent>,
        auto_exit_on_kill: bool,
    }

    impl ManagedChild for MockChild {
        fn wait(&mut self) -> BoxFuture<'_, io::Result<Option<i32>>> {
            Box::pin(async move {
                loop {
                    if let Some(code) = *self.exit_rx.borrow() {
                        return Ok(code);
                    }
                    if self.exit_rx.changed().await.is_err() {
                        return Ok(None);
                    }
                }
            })
        }

        fn start_kill(&mut self) -> io::Result<()> {
            let _ = self.events_tx.send(MockEvent::Killed { id: self.id });
            if self.auto_exit_on_kill {
                let _ = self.exit_tx.send(Some(Some(1)));
            }
            Ok(())
        }
    }

    struct MockLauncher {
        events_tx: mpsc::UnboundedSender<MockEvent>,
        controls: Arc<Mutex<Vec<MockControl>>>,
        fail_spawns: Arc<Mutex<usize>>,
        next_id: usize,
    }

    impl MockLauncher {
        fn new(
            events_tx: mpsc::UnboundedSender<MockEvent>,
            controls: Arc<Mutex<Vec<MockControl>>>,
            fail_spawns: Arc<Mutex<usize>>,
        ) -> Self {
            Self {
                events_tx,
                controls,
                fail_spawns,
                next_id: 0,
            }
        }
    }

    impl HelperLauncher for MockLauncher {
        fn spawn(
            &mut self,
            helper_exe: &Path,
            data_root: &Path,
        ) -> io::Result<Box<dyn ManagedChild>> {
            let mut fail = self.fail_spawns.lock().expect("fail_spawns lock");
            if *fail > 0 {
                *fail -= 1;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated spawn error",
                ));
            }
            drop(fail);

            self.next_id += 1;
            let id = self.next_id;
            let (exit_tx, exit_rx) = watch::channel(None);
            self.controls
                .lock()
                .expect("controls lock")
                .push(MockControl {
                    exit_tx: exit_tx.clone(),
                });
            let _ = self.events_tx.send(MockEvent::Spawned {
                id,
                helper_exe: helper_exe.to_path_buf(),
                data_root: data_root.to_path_buf(),
            });
            Ok(Box::new(MockChild {
                id,
                exit_rx,
                exit_tx,
                events_tx: self.events_tx.clone(),
                auto_exit_on_kill: true,
            }))
        }
    }

    fn setup_mock_layout() -> (tempfile::TempDir, CompanionLayout) {
        let dir = tempfile::tempdir().expect("tempdir");
        let install_dir = dir.path().join("PortableInstall");
        let data_root = dir.path().join("CustomDataRoot");
        let layout = CompanionLayout::from_install_and_data(install_dir, data_root);
        fs::create_dir_all(&layout.install_dir).expect("create install dir");
        fs::create_dir_all(&layout.data_root).expect("create data root");
        fs::write(&layout.core_exe, b"mock-core").expect("write core exe");
        fs::write(&layout.helper_exe, b"mock-remap").expect("write helper exe");
        (dir, layout)
    }

    fn write_toggle(layout: &CompanionLayout, body: &str) {
        fs::create_dir_all(layout.config_path.parent().expect("config parent"))
            .expect("create config parent");
        fs::write(&layout.config_path, body).expect("write toggle");
    }

    fn read_toggle_for_test(_data_root: &Path, config_path: &Path) -> bool {
        #[cfg(windows)]
        {
            super::inner::read_toggle_enabled_windows(_data_root, config_path)
        }
        #[cfg(not(windows))]
        {
            read_enabled_file_local(config_path)
        }
    }

    async fn next_event(rx: &mut mpsc::UnboundedReceiver<MockEvent>) -> MockEvent {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for mock event")
            .expect("mock event channel closed")
    }

    async fn assert_no_event(rx: &mut mpsc::UnboundedReceiver<MockEvent>, duration: Duration) {
        let result = tokio::time::timeout(duration, rx.recv()).await;
        assert!(result.is_err(), "unexpected mock event: {result:?}");
    }

    static TEST_RETRY_BACKOFFS: [Duration; 2] =
        [Duration::from_millis(15), Duration::from_millis(30)];

    fn test_config() -> SupervisorConfig {
        SupervisorConfig {
            poll_interval: Duration::from_millis(10),
            grace_timeout: Duration::from_millis(40),
            kill_timeout: Duration::from_millis(200),
            stable_reset: Duration::from_millis(60),
            retry_backoffs: &TEST_RETRY_BACKOFFS,
        }
    }

    #[tokio::test]
    async fn remap_requires_enabled_toggle_and_works_without_enrollment() {
        let (_tmp, layout) = setup_mock_layout();
        let evaluator = Arc::new(Mutex::new(CompanionEvaluator::new(layout.clone(), false)));
        let observed_toggle_off = Arc::new(Notify::new());

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let controls = Arc::new(Mutex::new(Vec::new()));
        let fail_spawns = Arc::new(Mutex::new(0usize));
        let launcher = MockLauncher::new(events_tx, Arc::clone(&controls), fail_spawns);
        let cancel = CancellationToken::new();

        let eval_for_probe = Arc::clone(&evaluator);
        let notify_for_probe = Arc::clone(&observed_toggle_off);
        let notify_arm = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let arm_for_probe = Arc::clone(&notify_arm);
        let config = SupervisorConfig {
            grace_timeout: Duration::from_millis(400),
            ..test_config()
        };

        let task = tokio::spawn(supervise_with(
            move || {
                let eval = Arc::clone(&eval_for_probe);
                let notify = Arc::clone(&notify_for_probe);
                let arm = Arc::clone(&arm_for_probe);
                async move {
                    let decision = eval
                        .lock()
                        .expect("eval lock")
                        .evaluate_with(read_toggle_for_test);
                    if matches!(
                        decision,
                        CompanionDecision::Stop(StopReason::ToggleDisabled)
                    ) && arm.swap(false, std::sync::atomic::Ordering::AcqRel)
                    {
                        notify.notify_one();
                    }
                    decision
                }
            },
            launcher,
            config,
            cancel.clone(),
        ));

        // Missing config -> never spawns.
        assert_no_event(&mut events_rx, Duration::from_millis(40)).await;

        // Toggle disabled or wrong JSON type -> never spawns.
        write_toggle(&layout, r#"{"enabled":false}"#);
        assert_no_event(&mut events_rx, Duration::from_millis(40)).await;
        write_toggle(&layout, r#"{"enabled":"true"}"#);
        assert_no_event(&mut events_rx, Duration::from_millis(40)).await;

        // Enabled toggle -> spawns once with exact portable/custom paths (no enrollment required).
        write_toggle(&layout, r#"{"enabled":true}"#);
        assert_eq!(
            next_event(&mut events_rx).await,
            MockEvent::Spawned {
                id: 1,
                helper_exe: layout.helper_exe.clone(),
                data_root: layout.data_root.clone(),
            }
        );
        assert_no_event(&mut events_rx, Duration::from_millis(40)).await;

        // Disabling toggle stops gracefully when the child exits within grace_timeout.
        notify_arm.store(true, std::sync::atomic::Ordering::Release);
        write_toggle(&layout, r#"{"enabled":false}"#);
        tokio::time::timeout(Duration::from_secs(2), observed_toggle_off.notified())
            .await
            .expect("supervisor observed toggle disabled");
        let _ = controls.lock().expect("controls lock")[0]
            .exit_tx
            .send(Some(Some(0)));
        assert_no_event(&mut events_rx, Duration::from_millis(50)).await;

        // Re-enabling with UTF-8 BOM and schemaVersion restarts immediately.
        write_toggle(&layout, "\u{feff}{\"schemaVersion\":1,\"enabled\":true}");
        assert_eq!(
            next_event(&mut events_rx).await,
            MockEvent::Spawned {
                id: 2,
                helper_exe: layout.helper_exe.clone(),
                data_root: layout.data_root.clone(),
            }
        );

        // Cancelling stops the active helper and terminates supervision.
        cancel.cancel();
        assert_eq!(
            next_event(&mut events_rx).await,
            MockEvent::Killed { id: 2 }
        );
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("supervise task timed out")
            .expect("supervise task panicked");
    }

    #[test]
    fn validates_windows_paths_for_installed_portable_and_custom_roots() {
        let core = r"C:\Users\Alice\AppData\Local\Programs\MyPowerTools\mpt-core.exe";
        let root = r"C:\Users\Alice\AppData\Local\MyPowerTools";

        let layout = validate_windows_invocation(core, root).expect("standard installed layout");
        assert_eq!(
            layout.helper_exe,
            PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\MyPowerTools\mpt-remap.exe")
        );
        assert_eq!(layout.data_root, PathBuf::from(root));

        // Accepts portable installs, dev builds, and custom MPT_DATA_ROOT directories.
        let portable = validate_windows_invocation(
            r"D:\Portable\MyPowerTools\mpt-core.exe",
            r"D:\Portable\Data",
        )
        .expect("portable layout");
        assert_eq!(
            portable.helper_exe,
            PathBuf::from(r"D:\Portable\MyPowerTools\mpt-remap.exe")
        );
        assert_eq!(portable.data_root, PathBuf::from(r"D:\Portable\Data"));

        let dev = validate_windows_invocation(
            r"D:\mpt2\target\debug\mpt-core.exe",
            r"C:\Users\Alice\AppData\Local\MyPowerTools-Dev",
        )
        .expect("dev layout");
        assert_eq!(
            dev.helper_exe,
            PathBuf::from(r"D:\mpt2\target\debug\mpt-remap.exe")
        );

        // Accepts case folding, forward slashes, and extended-length \\?\ prefix.
        assert!(
            validate_windows_invocation(
                r"\\?\C:\USERS\ALICE\APPDATA\LOCAL\PROGRAMS\MYPOWERTOOLS\MPT-CORE.EXE",
                r"C:/users/alice/appdata/local/mypowertools/",
            )
            .is_some()
        );

        // Rejects wrong executables, UNC, device paths, traversal, relative paths, control chars.
        let bad_cases = [
            (
                r"C:\Users\Alice\AppData\Local\Programs\MyPowerTools\MyPowerTools.Runner.exe",
                root,
            ),
            (&format!(r"{core}\"), root),
            (
                r"\\server\share\Local\Programs\MyPowerTools\mpt-core.exe",
                r"\\server\share\Local\MyPowerTools",
            ),
            (r"\\?\UNC\server\share\mpt-core.exe", root),
            (r"\\.\C:\mpt-core.exe", root),
            (
                r"C:\Users\Alice\AppData\Local\Programs\..\Programs\MyPowerTools\mpt-core.exe",
                root,
            ),
            (
                r"C:\Users\Alice\AppData\Local\Programs\.\MyPowerTools\mpt-core.exe",
                root,
            ),
            (
                r"C:\Users\Alice\AppData\Local\\Programs\MyPowerTools\mpt-core.exe",
                root,
            ),
            (r"mpt-core.exe", root),
            ("", root),
            (core, ""),
            (&format!("{core}\0"), root),
            (
                r"C:\Users\Alice\AppData\Local\Programs\MyPowerTools\mpt-core.exe.",
                root,
            ),
        ];
        for (e, r) in bad_cases {
            assert!(
                validate_windows_invocation(e, r).is_none(),
                "expected rejection for ({e:?}, {r:?})"
            );
        }
    }

    #[test]
    fn mtime_cache_avoids_idle_content_reads_and_invalidates_on_change() {
        let (_tmp, layout) = setup_mock_layout();
        write_toggle(&layout, r#"{"enabled":true}"#);

        let mut evaluator = CompanionEvaluator::new(layout.clone(), false);
        assert!(evaluator.verify_core_exe());

        for _ in 0..5 {
            assert_eq!(
                evaluator.evaluate_with(read_toggle_for_test),
                CompanionDecision::Run {
                    helper_exe: layout.helper_exe.clone(),
                    data_root: layout.data_root.clone(),
                }
            );
        }
        assert_eq!(evaluator.toggle_reads, 1);

        // Changing toggle length/content invalidates toggle cache.
        write_toggle(&layout, r#"{"enabled":false}"#);
        assert_eq!(
            evaluator.evaluate_with(read_toggle_for_test),
            CompanionDecision::Stop(StopReason::ToggleDisabled)
        );
        assert_eq!(evaluator.toggle_reads, 2);

        // Re-enabling re-reads toggle.
        write_toggle(&layout, r#"{"enabled":true}"#);
        assert_eq!(
            evaluator.evaluate_with(read_toggle_for_test),
            CompanionDecision::Run {
                helper_exe: layout.helper_exe.clone(),
                data_root: layout.data_root.clone(),
            }
        );
        assert_eq!(evaluator.toggle_reads, 3);

        // Deleting config clears cache without content reads.
        fs::remove_file(&layout.config_path).expect("remove config");
        assert_eq!(
            evaluator.evaluate_with(read_toggle_for_test),
            CompanionDecision::Stop(StopReason::ToggleDisabled)
        );
        assert_eq!(evaluator.toggle_reads, 3);

        // Verify strict JSON parsing helpers match config.rs contract.
        assert!(parse_enabled_json(r#"{"enabled":true}"#));
        assert!(parse_enabled_json(
            "\u{feff}{\"schemaVersion\":1,\"enabled\":true}"
        ));
        assert!(!parse_enabled_json(r#"{"enabled":false}"#));
        assert!(!parse_enabled_json(r#"{"enabled":"true"}"#));
        assert!(!parse_enabled_json(r#"{"enabled":1}"#));
        assert!(!parse_enabled_json(r#"{}"#));
        assert!(!parse_enabled_json("not-json"));
    }

    #[test]
    fn rejects_directories_empty_files_oversized_files_and_symlinks() {
        let (_tmp, layout) = setup_mock_layout();
        write_toggle(&layout, r#"{"enabled":true}"#);

        // Empty helper executable fails closed.
        fs::write(&layout.helper_exe, b"").expect("empty helper");
        let mut eval = CompanionEvaluator::new(layout.clone(), false);
        assert_eq!(
            eval.evaluate_with(read_toggle_for_test),
            CompanionDecision::Stop(StopReason::HelperUnavailable)
        );
        fs::write(&layout.helper_exe, b"mock-remap").expect("restore helper");

        // Oversized config fails closed.
        let big_cfg = format!(
            "{{\"enabled\":true,\"pad\":\"{}\"}}",
            "a".repeat(MAX_CONFIG_BYTES as usize)
        );
        write_toggle(&layout, &big_cfg);
        assert!(!read_enabled_file_local(&layout.config_path));
        assert_eq!(
            eval.evaluate_with(read_toggle_for_test),
            CompanionDecision::Stop(StopReason::ToggleDisabled)
        );
        write_toggle(&layout, r#"{"enabled":true}"#);

        // Symlink checks across config, config parent dir, helper, and core exe.
        let outside = tempfile::tempdir().expect("outside tempdir");
        let real_cfg = outside.path().join("win-space-shift.json");
        fs::write(&real_cfg, r#"{"enabled":true}"#).expect("write outside cfg");
        let real_bin = outside.path().join("bin.exe");
        fs::write(&real_bin, b"outside-bin").expect("write outside bin");

        fn try_symlink_file(src: &Path, dst: &Path) -> bool {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(src, dst).is_ok()
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(src, dst).is_ok()
            }
        }

        fn try_symlink_dir(src: &Path, dst: &Path) -> bool {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(src, dst).is_ok()
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(src, dst).is_ok()
            }
        }

        fs::remove_file(&layout.config_path).expect("remove cfg");
        if try_symlink_file(&real_cfg, &layout.config_path) {
            assert_eq!(
                eval.evaluate_with(read_toggle_for_test),
                CompanionDecision::Stop(StopReason::ToggleDisabled)
            );
            fs::remove_file(&layout.config_path).expect("remove cfg symlink");
        }
        write_toggle(&layout, r#"{"enabled":true}"#);

        let cfg_dir = layout.config_path.parent().expect("cfg parent");
        fs::remove_dir_all(cfg_dir).expect("remove cfg dir");
        if try_symlink_dir(outside.path(), cfg_dir) {
            assert_eq!(
                eval.evaluate_with(read_toggle_for_test),
                CompanionDecision::Stop(StopReason::ToggleDisabled)
            );
            fs::remove_dir(cfg_dir).expect("remove cfg dir symlink");
        }
        write_toggle(&layout, r#"{"enabled":true}"#);

        fs::remove_file(&layout.helper_exe).expect("remove helper");
        if try_symlink_file(&real_bin, &layout.helper_exe) {
            assert_eq!(
                eval.evaluate_with(read_toggle_for_test),
                CompanionDecision::Stop(StopReason::HelperUnavailable)
            );
            fs::remove_file(&layout.helper_exe).expect("remove helper symlink");
        }
        fs::write(&layout.helper_exe, b"mock-remap").expect("restore helper");

        fs::remove_file(&layout.core_exe).expect("remove core");
        if try_symlink_file(&real_bin, &layout.core_exe) {
            assert!(!eval.verify_core_exe());
            fs::remove_file(&layout.core_exe).expect("remove core symlink");
        }
    }

    #[tokio::test]
    async fn handles_spawn_errors_child_exit_retry_forced_stop_and_early_cancel() {
        // Already-cancelled token performs zero probes and zero spawns.
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let controls = Arc::new(Mutex::new(Vec::new()));
        let fail_spawns = Arc::new(Mutex::new(0usize));
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probes_ref = Arc::clone(&probes);
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        supervise_with(
            move || {
                probes_ref.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                async { CompanionDecision::Stop(StopReason::ToggleDisabled) }
            },
            MockLauncher::new(events_tx, Arc::clone(&controls), Arc::clone(&fail_spawns)),
            test_config(),
            cancelled,
        )
        .await;
        assert_eq!(probes.load(std::sync::atomic::Ordering::Acquire), 0);
        assert!(events_rx.try_recv().is_err());

        // Spawn failure retries with backoff; child exit retries; helper disappearance stops.
        let (_tmp, layout) = setup_mock_layout();
        write_toggle(&layout, r#"{"enabled":true}"#);

        let evaluator = Arc::new(Mutex::new(CompanionEvaluator::new(layout.clone(), false)));
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let controls = Arc::new(Mutex::new(Vec::new()));
        let fail_spawns = Arc::new(Mutex::new(1usize));
        let cancel = CancellationToken::new();
        let eval_ref = Arc::clone(&evaluator);
        let task = tokio::spawn(supervise_with(
            move || {
                let eval = Arc::clone(&eval_ref);
                async move {
                    eval.lock()
                        .expect("eval lock")
                        .evaluate_with(read_toggle_for_test)
                }
            },
            MockLauncher::new(events_tx, Arc::clone(&controls), Arc::clone(&fail_spawns)),
            test_config(),
            cancel.clone(),
        ));

        // First spawn fails, retry succeeds.
        assert_eq!(
            next_event(&mut events_rx).await,
            MockEvent::Spawned {
                id: 1,
                helper_exe: layout.helper_exe.clone(),
                data_root: layout.data_root.clone(),
            }
        );

        // Simulate unexpected exit -> supervisor restarts after retry backoff.
        let _ = controls.lock().expect("controls lock")[0]
            .exit_tx
            .send(Some(Some(7)));
        assert_eq!(
            next_event(&mut events_rx).await,
            MockEvent::Spawned {
                id: 2,
                helper_exe: layout.helper_exe.clone(),
                data_root: layout.data_root.clone(),
            }
        );

        // Wait past stable_reset so next exit resets backoff cleanly.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = controls.lock().expect("controls lock")[1]
            .exit_tx
            .send(Some(Some(0)));
        assert_eq!(
            next_event(&mut events_rx).await,
            MockEvent::Spawned {
                id: 3,
                helper_exe: layout.helper_exe.clone(),
                data_root: layout.data_root.clone(),
            }
        );

        // Deleting helper_exe stops the running child.
        fs::remove_file(&layout.helper_exe).expect("remove helper exe");
        assert_eq!(
            next_event(&mut events_rx).await,
            MockEvent::Killed { id: 3 }
        );

        // Restoring helper_exe restarts; toggling off forces kill when child ignores grace window.
        fs::write(&layout.helper_exe, b"mock-remap").expect("restore helper exe");
        assert_eq!(
            next_event(&mut events_rx).await,
            MockEvent::Spawned {
                id: 4,
                helper_exe: layout.helper_exe.clone(),
                data_root: layout.data_root.clone(),
            }
        );
        write_toggle(&layout, r#"{"enabled":false}"#);
        assert_eq!(
            next_event(&mut events_rx).await,
            MockEvent::Killed { id: 4 }
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("task exit timeout")
            .expect("task join");
    }
}
