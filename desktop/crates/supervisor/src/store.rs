use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::types::{SupervisorError, UnitRuntimeState, UnitSpec};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Validates a unit identifier before registering or persisting it.
pub fn validate_unit_id(unit_id: &str) -> Result<(), SupervisorError> {
    let trimmed = unit_id.trim();
    if trimmed.is_empty() {
        return Err(SupervisorError::InvalidUnitId {
            unit_id: unit_id.to_owned(),
            reason: "unit id cannot be empty".to_owned(),
        });
    }
    if trimmed == "." || trimmed == ".." {
        return Err(SupervisorError::InvalidUnitId {
            unit_id: unit_id.to_owned(),
            reason: "unit id cannot be '.' or '..'".to_owned(),
        });
    }
    if trimmed.contains(['/', '\\', '\0']) {
        return Err(SupervisorError::InvalidUnitId {
            unit_id: unit_id.to_owned(),
            reason: "unit id cannot contain path separators or NUL".to_owned(),
        });
    }
    Ok(())
}

/// Converts a unit id into a safe single filename component.
pub fn sanitize_file_name(unit_id: &str) -> String {
    let mut out = String::with_capacity(unit_id.len());
    for ch in unit_id.chars() {
        let invalid =
            ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*');
        out.push(if invalid { '_' } else { ch });
    }
    if out.is_empty() || out == "." || out == ".." {
        "_unit".to_owned()
    } else {
        out
    }
}

/// Writes UTF-8 content to `target` via a synced sibling temp file and atomic rename.
pub fn write_file_atomically(target: &Path, content: &str) -> Result<(), SupervisorError> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| SupervisorError::Io {
        context: format!("create directory '{}'", parent.display()),
        source,
    })?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!("{file_name}.{}.{seq}.tmp", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&temp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(SupervisorError::Io {
            context: format!("write temp file '{}'", temp_path.display()),
            source,
        });
    }

    if let Err(source) = fs::rename(&temp_path, target) {
        let _ = fs::remove_file(&temp_path);
        return Err(SupervisorError::Io {
            context: format!("replace '{}'", target.display()),
            source,
        });
    }

    Ok(())
}

/// Persists per-unit runtime state under `<state_root>/units/<sanitized>.json`.
///
/// Mirrors legacy `UnitStateStore` with atomic writes and tolerant reads.
#[derive(Clone)]
pub struct StateStore {
    units_dir: PathBuf,
    file_locks: Arc<Mutex<BTreeMap<String, Arc<Mutex<()>>>>>,
}

impl StateStore {
    pub fn new(state_root: impl AsRef<Path>) -> Result<Self, SupervisorError> {
        let units_dir = state_root.as_ref().join("units");
        fs::create_dir_all(&units_dir).map_err(|source| SupervisorError::Io {
            context: format!("create state units directory '{}'", units_dir.display()),
            source,
        })?;
        Ok(Self {
            units_dir,
            file_locks: Arc::new(Mutex::new(BTreeMap::new())),
        })
    }

    pub fn units_dir(&self) -> &Path {
        &self.units_dir
    }

    pub fn save(&self, state: &UnitRuntimeState) -> Result<(), SupervisorError> {
        let lock = self.unit_lock(&state.unit_id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.path_for(&state.unit_id);
        let json = serde_json::to_string_pretty(state).map_err(|source| SupervisorError::Json {
            context: format!("serialize runtime state for '{}'", state.unit_id),
            source,
        })?;
        write_file_atomically(&path, &json)
    }

    pub fn load(&self, unit_id: &str) -> Option<UnitRuntimeState> {
        let path = self.path_for(unit_id);
        let text = fs::read_to_string(path).ok()?;
        serde_json::from_str::<UnitRuntimeState>(&text).ok()
    }

    pub fn delete(&self, unit_id: &str) {
        let lock = self.unit_lock(unit_id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.path_for(unit_id);
        let _ = fs::remove_file(path);
    }

    fn path_for(&self, unit_id: &str) -> PathBuf {
        self.units_dir
            .join(format!("{}.json", sanitize_file_name(unit_id)))
    }

    fn unit_lock(&self, unit_id: &str) -> Arc<Mutex<()>> {
        let key = unit_id.to_ascii_lowercase();
        let mut map = self.file_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

/// Loads, syncs, reloads, and persists unit specs under `<deploy_root>/units/*.json`.
///
/// Mirrors legacy `ServiceUnitCatalog`:
/// - Unreadable or half-written manifests keep their previously loaded good definition.
/// - Deleted manifests are removed from the catalog on reload.
/// - Absolute POSIX paths are preserved verbatim even on Windows.
pub struct UnitCatalog {
    deploy_root: PathBuf,
    units_dir: PathBuf,
    payload_root: Option<PathBuf>,
    data_root: Option<PathBuf>,
    install_root: Option<PathBuf>,
    manifests: Mutex<BTreeMap<String, UnitSpec>>,
}

impl UnitCatalog {
    pub fn new(
        deploy_root: impl Into<PathBuf>,
        payload_root: Option<PathBuf>,
        data_root: Option<PathBuf>,
        install_root: Option<PathBuf>,
    ) -> Self {
        let deploy_root = deploy_root.into();
        let units_dir = deploy_root.join("units");
        Self {
            deploy_root,
            units_dir,
            payload_root,
            data_root,
            install_root,
            manifests: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn deploy_root(&self) -> &Path {
        &self.deploy_root
    }

    pub fn units_dir(&self) -> &Path {
        &self.units_dir
    }

    /// Returns a snapshot of all currently loaded specs in deterministic order.
    pub fn manifests(&self) -> Vec<UnitSpec> {
        self.manifests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Looks up a loaded unit spec by ASCII case-insensitive ID.
    pub fn get(&self, unit_id: &str) -> Option<UnitSpec> {
        let key = unit_id.to_ascii_lowercase();
        self.manifests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
    }

    /// Persists an updated unit spec atomically to `<deploy_root>/units/<sanitized>.json`
    /// and updates the in-memory catalog cache.
    pub fn save_spec(&self, spec: &UnitSpec) -> Result<(), SupervisorError> {
        validate_unit_id(&spec.id)?;
        let path = self
            .units_dir
            .join(format!("{}.json", sanitize_file_name(&spec.id)));
        let json = serde_json::to_string_pretty(spec).map_err(|source| SupervisorError::Json {
            context: format!("serialize unit spec '{}'", spec.id),
            source,
        })?;
        write_file_atomically(&path, &json)?;
        self.manifests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(spec.id.to_ascii_lowercase(), spec.clone());
        Ok(())
    }

    /// Materializes shipped templates from `<payload_root>/*/unit-manifest.json`
    /// atomically into `<deploy_root>/units/<id>.json`. Custom units are preserved.
    pub fn sync_from_payload(&self) -> usize {
        let Some(payload_root) = self.payload_root.as_deref() else {
            return 0;
        };
        if !payload_root.is_dir() {
            return 0;
        }
        let effective_install = self
            .install_root
            .clone()
            .or_else(|| payload_root.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| payload_root.to_path_buf());
        let effective_data = self
            .data_root
            .clone()
            .or_else(|| self.deploy_root.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| self.deploy_root.clone());

        if fs::create_dir_all(&self.units_dir).is_err() {
            return 0;
        }

        let Ok(entries) = fs::read_dir(payload_root) else {
            return 0;
        };
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort_by(|a, b| {
            a.to_string_lossy()
                .to_ascii_lowercase()
                .cmp(&b.to_string_lossy().to_ascii_lowercase())
        });

        let mut synced = 0usize;
        for unit_dir in dirs {
            let template_path = unit_dir.join("unit-manifest.json");
            if !template_path.is_file() {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&template_path) else {
                continue;
            };
            let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let Some(unit_id) = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            let dir_name = unit_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !unit_id.eq_ignore_ascii_case(dir_name) {
                continue;
            }
            let raw_exec = obj
                .get("exec")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            if raw_exec.is_empty() {
                continue;
            }

            let mut bin_root = unit_dir.join("bin");
            let exec_file_name = Path::new(&raw_exec)
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&raw_exec));
            let mut resolved_exec = bin_root.join(&exec_file_name);
            if !resolved_exec.is_file() {
                let fallback = unit_dir.join(&raw_exec);
                if fallback.is_file() {
                    bin_root = fallback
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| unit_dir.clone());
                    resolved_exec = fallback;
                } else {
                    continue;
                }
            }

            let tool_id = obj
                .get("toolId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            let tool_data_root = if tool_id.is_empty() {
                effective_data.join("state").join("tools").join(&unit_id)
            } else {
                effective_data.join("state").join("tools").join(&tool_id)
            };

            obj.insert(
                "exec".to_owned(),
                Value::String(resolved_exec.to_string_lossy().into_owned()),
            );
            obj.insert(
                "workingDirectory".to_owned(),
                Value::String(bin_root.to_string_lossy().into_owned()),
            );

            let mut env_obj = Map::new();
            if let Some(Value::Object(existing_env)) = obj.get("environment") {
                for (k, v) in existing_env {
                    if let Some(s) = v.as_str() {
                        env_obj.insert(k.clone(), Value::String(expand_path(s)));
                    }
                }
            }
            env_obj.insert(
                "MPT_DATA_ROOT".to_owned(),
                Value::String(effective_data.to_string_lossy().into_owned()),
            );
            env_obj.insert(
                "MPT_TOOL_DATA_ROOT".to_owned(),
                Value::String(tool_data_root.to_string_lossy().into_owned()),
            );
            env_obj.insert(
                "MPT_INSTALL_ROOT".to_owned(),
                Value::String(effective_install.to_string_lossy().into_owned()),
            );
            obj.insert("environment".to_owned(), Value::Object(env_obj));

            let mut seen_roots = BTreeSet::new();
            let mut roots = Vec::new();
            if let Some(Value::Array(existing_roots)) = obj.get("dataRoots") {
                for item in existing_roots {
                    if let Some(s) = item.as_str()
                        && !s.trim().is_empty()
                    {
                        let expanded = expand_path(s);
                        let key = if cfg!(windows) {
                            expanded.to_ascii_lowercase()
                        } else {
                            expanded.clone()
                        };
                        if seen_roots.insert(key) {
                            roots.push(Value::String(expanded));
                        }
                    }
                }
            }
            let tool_data_str = tool_data_root.to_string_lossy().into_owned();
            let tool_data_key = if cfg!(windows) {
                tool_data_str.to_ascii_lowercase()
            } else {
                tool_data_str.clone()
            };
            if seen_roots.insert(tool_data_key) {
                roots.push(Value::String(tool_data_str));
            }
            obj.insert("dataRoots".to_owned(), Value::Array(roots));

            if let Some(Value::Array(args)) = obj.get_mut("arguments") {
                let mut i = 0;
                while i + 1 < args.len() {
                    if args[i].as_str() == Some("--heartbeat-file") {
                        let heartbeat = effective_data
                            .join("state")
                            .join(format!("{unit_id}.heartbeat"));
                        args[i + 1] = Value::String(heartbeat.to_string_lossy().into_owned());
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }

            let Ok(serialized) = serde_json::to_string_pretty(&Value::Object(obj)) else {
                continue;
            };
            let target = self
                .units_dir
                .join(format!("{}.json", sanitize_file_name(&unit_id)));
            if let Ok(existing) = fs::read_to_string(&target)
                && existing == serialized
            {
                synced += 1;
                continue;
            }
            if write_file_atomically(&target, &serialized).is_ok() {
                synced += 1;
            }
        }

        synced
    }

    /// Reloads unit manifests from `<deploy_root>/units/*.json`.
    pub fn reload(&self) -> usize {
        self.sync_from_payload();

        let mut guard = self.manifests.lock().unwrap_or_else(|e| e.into_inner());
        if !self.units_dir.is_dir() {
            guard.clear();
            return 0;
        }

        let mut loaded: BTreeMap<String, UnitSpec> = BTreeMap::new();
        if let Ok(entries) = fs::read_dir(&self.units_dir) {
            let mut files: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                })
                .collect();
            files.sort();

            for file in files {
                let parsed = fs::read_to_string(&file)
                    .ok()
                    .and_then(|text| parse_manifest(&text, file.parent()).ok());
                if let Some(spec) = parsed {
                    loaded.insert(spec.id.to_ascii_lowercase(), spec);
                } else if let Some(stem) = file.file_stem().and_then(|s| s.to_str())
                    && let Some(previous) = guard.get(&stem.to_ascii_lowercase())
                {
                    loaded.insert(previous.id.to_ascii_lowercase(), previous.clone());
                }
            }
        }

        *guard = loaded;
        guard.len()
    }
}

/// Parses a unit manifest JSON string with path/environment expansion matching `ServiceUnitCatalog`.
pub fn parse_manifest(
    json: &str,
    manifest_dir: Option<&Path>,
) -> Result<UnitSpec, SupervisorError> {
    let mut spec: UnitSpec =
        serde_json::from_str(json).map_err(|source| SupervisorError::Json {
            context: "parse unit manifest".to_owned(),
            source,
        })?;
    validate_unit_id(&spec.id)?;
    if !spec.exec.trim().is_empty() {
        spec.exec = resolve_manifest_path(&spec.exec, manifest_dir);
    }
    spec.arguments = spec
        .arguments
        .into_iter()
        .map(|a| expand_path(&a))
        .collect();
    spec.working_directory = spec
        .working_directory
        .map(|d| resolve_manifest_path(&d, manifest_dir))
        .filter(|d| !d.trim().is_empty());
    spec.environment = spec
        .environment
        .into_iter()
        .map(|(k, v)| (k, expand_path(&v)))
        .collect();
    spec.readiness.address = expand_path(&spec.readiness.address);
    spec.data_roots = spec
        .data_roots
        .into_iter()
        .map(|d| expand_path(&d))
        .collect();
    Ok(spec)
}

fn resolve_manifest_path(raw: &str, relative_to: Option<&Path>) -> String {
    let expanded = expand_path(raw);
    if expanded.trim().is_empty() || is_rooted_or_posix_abs(&expanded) {
        return expanded;
    }
    match relative_to {
        Some(base) => base.join(&expanded).to_string_lossy().into_owned(),
        None => expanded,
    }
}

/// Returns `true` for drive-rooted Windows paths, UNC paths, or POSIX paths starting with `/`.
pub fn is_rooted_or_posix_abs(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with(r"\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
}

/// Returns `true` only when `path` is fully qualified on the current OS (declining drive-relative
/// paths such as `/opt/foo` on Windows for process-discovery safety).
pub fn is_fully_qualified_os_path(path: &str) -> bool {
    if cfg!(windows) {
        let bytes = path.as_bytes();
        path.starts_with(r"\\")
            || (bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/'))
    } else {
        path.starts_with('/')
    }
}

/// Expands `%VAR%`, `$TMPDIR`, `${TMPDIR}`, `$HOME`, `${HOME}`, and leading `~`.
///
/// Matches legacy `ServiceUnitCatalog.Expand`: only rewrites `/` to `\` on Windows when the
/// expanded result is rooted on Windows, leaving POSIX absolute paths verbatim.
pub fn expand_path(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut expanded = expand_percent_vars(input);
    let temp_root = std::env::temp_dir()
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .to_owned();
    let home_root = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default()
        .trim_end_matches(['/', '\\'])
        .to_owned();

    expanded = expanded
        .replace("${TMPDIR}", &temp_root)
        .replace("$TMPDIR", &temp_root);
    if !home_root.is_empty() {
        expanded = expanded
            .replace("${HOME}", &home_root)
            .replace("$HOME", &home_root);
        if expanded == "~" {
            return home_root;
        }
        if let Some(rest) = expanded
            .strip_prefix("~/")
            .or_else(|| expanded.strip_prefix("~\\"))
        {
            let joined = Path::new(&home_root)
                .join(rest)
                .to_string_lossy()
                .into_owned();
            return normalize_separators(joined);
        }
    }
    normalize_separators(expanded)
}

fn expand_percent_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        if let Some(end) = after_start.find('%') {
            let name = &after_start[..end];
            if !name.is_empty()
                && let Ok(val) = std::env::var(name)
            {
                out.push_str(&val);
                rest = &after_start[end + 1..];
                continue;
            }
            out.push('%');
            rest = after_start;
        } else {
            out.push('%');
            rest = after_start;
        }
    }
    out.push_str(rest);
    out
}

fn normalize_separators(path: String) -> String {
    if !cfg!(windows) || path.is_empty() {
        return path;
    }
    let bytes = path.as_bytes();
    let rooted_here = (bytes.len() >= 2 && bytes[1] == b':') || path.starts_with(r"\\");
    if rooted_here {
        path.replace('/', "\\")
    } else {
        path
    }
}

/// Consults persisted `modules.enabled.json` switches at activation boundaries.
///
/// Mirrors legacy `ComponentActivationPolicy`:
/// - Returns `true` when no `modules.enabled.json` or no `modules_root` exists.
/// - Fails closed (`false`) when `modules.enabled.json` exists but is unreadable or invalid.
/// - Resolves `ownerModuleId` from `<modules_root>/*/ui/tool.json` and nested
///   `<modules_root>/*/modules/*/ui/tool.json`.
#[derive(Clone)]
pub struct ActivationPolicy {
    modules_root: PathBuf,
    state_file: PathBuf,
}

impl ActivationPolicy {
    pub fn new(modules_root: impl Into<PathBuf>, state_root: impl AsRef<Path>) -> Self {
        Self {
            modules_root: modules_root.into(),
            state_file: state_root.as_ref().join("modules.enabled.json"),
        }
    }

    pub fn allows(&self, tool_id: &str) -> bool {
        if !self.state_file.exists() || !self.modules_root.is_dir() {
            return true;
        }
        let Some(owner) = self.resolve_owner(tool_id) else {
            return true;
        };
        let Ok(text) = fs::read_to_string(&self.state_file) else {
            return false;
        };
        let Ok(root) = serde_json::from_str::<Value>(&text) else {
            return false;
        };
        let contains = |key: &str| {
            root.get(key).and_then(Value::as_array).is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|id| id.eq_ignore_ascii_case(&owner))
            })
        };
        if contains("DisabledModules") {
            return false;
        }
        let allowlist = root
            .get("DefaultMode")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("allowlist"));
        !allowlist || contains("EnabledModules")
    }

    fn resolve_owner(&self, tool_id: &str) -> Option<String> {
        let entries = fs::read_dir(&self.modules_root).ok()?;
        for entry in entries.flatten() {
            let package = entry.path();
            if !package.is_dir() {
                continue;
            }
            if let Some(owner) = read_owner(&package, tool_id) {
                return Some(owner);
            }
            let nested_dir = package.join("modules");
            if let Ok(children) = fs::read_dir(nested_dir) {
                for child in children.flatten() {
                    let child_path = child.path();
                    if child_path.is_dir()
                        && let Some(owner) = read_owner(&child_path, tool_id)
                    {
                        return Some(owner);
                    }
                }
            }
        }
        None
    }
}

fn read_owner(dir: &Path, tool_id: &str) -> Option<String> {
    let tool_json = dir.join("ui").join("tool.json");
    let text = fs::read_to_string(tool_json).ok()?;
    let root = serde_json::from_str::<Value>(&text).ok()?;
    let id = root.get("toolId").and_then(Value::as_str)?;
    if !id.eq_ignore_ascii_case(tool_id) {
        return None;
    }
    root.get("ownerModuleId")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Orders unit specs so each unit appears after every installed dependency listed in `depends_on`.
///
/// Mirrors legacy `ServiceManagerEngine.OrderByDependencies`:
/// - Unrelated units keep deterministic ASCII case-insensitive order by id.
/// - Missing dependencies are skipped.
/// - Dependency cycles are broken deterministically so every unit appears exactly once.
pub fn order_by_dependencies(specs: &[UnitSpec]) -> (Vec<UnitSpec>, Vec<String>) {
    let mut by_id: BTreeMap<String, &UnitSpec> = BTreeMap::new();
    for spec in specs {
        by_id.insert(spec.id.to_ascii_lowercase(), spec);
    }

    let mut ordered = Vec::with_capacity(by_id.len());
    let mut placed: BTreeSet<String> = BTreeSet::new();
    let mut visiting: BTreeSet<String> = BTreeSet::new();
    let mut warnings = Vec::new();

    fn visit<'a>(
        spec: &'a UnitSpec,
        by_id: &BTreeMap<String, &'a UnitSpec>,
        placed: &mut BTreeSet<String>,
        visiting: &mut BTreeSet<String>,
        ordered: &mut Vec<UnitSpec>,
        warnings: &mut Vec<String>,
    ) {
        let key = spec.id.to_ascii_lowercase();
        if placed.contains(&key) {
            return;
        }
        if !visiting.insert(key.clone()) {
            warnings.push(format!(
                "unit '{}' is part of a dependsOn cycle; starting without waiting for that dependency",
                spec.id
            ));
            return;
        }
        for dep in &spec.depends_on {
            if let Some(required) = by_id.get(&dep.to_ascii_lowercase()) {
                visit(required, by_id, placed, visiting, ordered, warnings);
            }
        }
        visiting.remove(&key);
        placed.insert(key);
        ordered.push(spec.clone());
    }

    for spec in by_id.values() {
        visit(
            spec,
            &by_id,
            &mut placed,
            &mut visiting,
            &mut ordered,
            &mut warnings,
        );
    }

    (ordered, warnings)
}
