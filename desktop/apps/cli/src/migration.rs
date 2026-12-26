//! Explicit legacy state migration CLI adapter (`mpt migrate`).
//!
//! Wraps `mpt_storage::Store` and `mpt_storage::LegacyMigrationOptions` with strict
//! explicit absolute root validation, alias/overlap rejection, non-blocking exclusive
//! `state/rust-core.lock` locking during `--apply`, and counts-only output.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use fs2::FileExt;
use mpt_storage::{
    LegacyConflictPolicy, LegacyMigrationOptions, LegacyMigrationPlan, StorageError, Store,
    canonical_tool_product_id, is_within,
};
use serde::Serialize;

use crate::args::{has_help_flag, write_line_tolerant};

const MAX_SYMLINK_HOPS: usize = 16;
const CORE_LOCK_RELATIVE: &str = "state/rust-core.lock";
const USAGE_LINE: &str = "Usage: mpt migrate --from <abs-path> --data-root <abs-path> [--apply] [--json]";

struct MigrationArgs {
    from: PathBuf,
    data_root: PathBuf,
    apply: bool,
    json: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MigrationOutput {
    schema_version: u32,
    mode: &'static str,
    source_exists: bool,
    applied: bool,
    has_changes: bool,
    backup_verified: bool,
    post_write_verified: bool,
    written_count: usize,
    skipped_count: usize,
    total_items: usize,
    create_count: usize,
    merge_count: usize,
    replace_count: usize,
    skip_unchanged_count: usize,
    skip_conflict_count: usize,
    skip_invalid_count: usize,
    excluded_count: usize,
    warning_count: usize,
}

impl MigrationOutput {
    fn from_plan(plan: &LegacyMigrationPlan, mode: &'static str) -> Self {
        let s = &plan.summary;
        let skipped_count = s.skip_unchanged_count + s.skip_conflict_count + s.skip_invalid_count;
        Self {
            schema_version: plan.schema_version,
            mode,
            source_exists: plan.source_exists,
            applied: false,
            has_changes: plan.has_changes(),
            backup_verified: false,
            post_write_verified: false,
            written_count: 0,
            skipped_count,
            total_items: s.total_items,
            create_count: s.create_count,
            merge_count: s.merge_count,
            replace_count: s.replace_count,
            skip_unchanged_count: s.skip_unchanged_count,
            skip_conflict_count: s.skip_conflict_count,
            skip_invalid_count: s.skip_invalid_count,
            excluded_count: s.excluded_count,
            warning_count: s.warning_count,
        }
    }
}

struct TargetLockGuard(fs::File);

impl Drop for TargetLockGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

/// Runs `mpt migrate --from <path> --data-root <path> [--apply] [--json]`.
///
/// Preview (plan-only) is the default and performs no filesystem mutations. Output contains
/// counts and status booleans only, never secret values, raw paths, or file contents.
pub fn run_migration<W: std::io::Write + ?Sized, E: std::io::Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    if has_help_flag(args) {
        print_usage(stdout);
        return 0;
    }

    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            write_line_tolerant(stderr, msg);
            write_line_tolerant(stderr, USAGE_LINE);
            return 2;
        }
    };

    if let Err(msg) = validate_distinct_roots(&parsed.from, &parsed.data_root) {
        write_line_tolerant(stderr, msg);
        return 2;
    }

    if let Err(msg) = validate_directory_if_present(&parsed.from, "source") {
        write_line_tolerant(stderr, msg);
        return 1;
    }

    if let Err(msg) = validate_directory_if_present(&parsed.data_root, "target") {
        write_line_tolerant(stderr, msg);
        return 1;
    }

    let options = migration_options();
    let store = Store::new(parsed.data_root.clone());

    if !parsed.apply {
        let plan = match store.plan_legacy_migration(&parsed.from, &options) {
            Ok(plan) => plan,
            Err(_) => {
                write_line_tolerant(stderr, "Legacy migration preview failed.");
                return 1;
            }
        };
        let output = MigrationOutput::from_plan(&plan, "preview");
        return emit_output(&output, parsed.json, stdout, stderr);
    }

    // Refuse immediately if the target already has a lock file held by a running core.
    let mut lock_guard = match try_lock_existing_target(&parsed.data_root) {
        Ok(guard) => guard,
        Err(msg) => {
            write_line_tolerant(stderr, msg);
            return 1;
        }
    };

    let plan = match store.plan_legacy_migration(&parsed.from, &options) {
        Ok(plan) => plan,
        Err(_) => {
            write_line_tolerant(stderr, "Legacy migration preview failed.");
            return 1;
        }
    };

    if !plan.has_changes() {
        let output = MigrationOutput::from_plan(&plan, "apply");
        return emit_output(&output, parsed.json, stdout, stderr);
    }

    if lock_guard.is_none() {
        match acquire_target_lock(&parsed.data_root, true) {
            Ok(guard) => lock_guard = Some(guard),
            Err(msg) => {
                write_line_tolerant(stderr, msg);
                return 1;
            }
        }
    }

    if let Err(msg) = validate_distinct_roots(&parsed.from, &parsed.data_root) {
        write_line_tolerant(stderr, msg);
        return 2;
    }

    let report = match store.import_legacy_migration(&parsed.from, &options) {
        Ok(report) => report,
        Err(StorageError::Migration {
            rolled_back: true, ..
        }) => {
            write_line_tolerant(
                stderr,
                "Legacy migration failed; pre-import backup was restored.",
            );
            return 1;
        }
        Err(StorageError::Migration {
            rolled_back: false, ..
        }) => {
            write_line_tolerant(
                stderr,
                "Legacy migration failed; rollback did not complete.",
            );
            return 1;
        }
        Err(_) => {
            write_line_tolerant(stderr, "Legacy migration failed.");
            return 1;
        }
    };

    drop(lock_guard);

    let mut output = MigrationOutput::from_plan(&report.plan, "apply");
    output.applied = report.applied;
    output.backup_verified = report.backup_verified;
    output.post_write_verified = report.post_write_verified;
    output.written_count = report.written_paths.len();
    output.skipped_count = report.skipped_paths.len();
    emit_output(&output, parsed.json, stdout, stderr)
}

fn print_usage<W: Write + ?Sized>(stdout: &mut W) {
    write_line_tolerant(stdout, USAGE_LINE);
    write_line_tolerant(stdout, "");
    write_line_tolerant(stdout, "Options:");
    write_line_tolerant(
        stdout,
        "  --from <abs-path>       Explicit absolute legacy data root directory.",
    );
    write_line_tolerant(
        stdout,
        "  --data-root <abs-path>  Explicit absolute target data root directory.",
    );
    write_line_tolerant(
        stdout,
        "  --apply                 Apply planned changes (default is read-only preview).",
    );
    write_line_tolerant(
        stdout,
        "  --json                  Emit counts-only JSON summary.",
    );
}

fn migration_options() -> LegacyMigrationOptions {
    LegacyMigrationOptions {
        conflict_policy: LegacyConflictPolicy::KeepTarget,
        product_id_normalizer: Some(Box::new(canonical_tool_product_id)),
        include_module_settings: true,
        include_tool_directories: true,
        include_module_states: true,
        include_shortcuts: true,
        include_tool_preferences: true,
        include_shell_preferences: true,
        include_labels: true,
        include_process_policies: true,
        include_module_events: true,
        include_notifications: true,
        // Explicitly excluded: dev source mappings and opaque file trees (which in current
        // mpt-storage do not filter executables and skip_token_files is false for module_data).
        include_dev_source_mappings: false,
        include_mac_preferences: true,
        include_module_data: false,
        include_tool_data: false,
        include_custom_tools: false,
        backup_label: Some("cli-legacy-migration".to_owned()),
        verify_backup_before_apply: true,
        verify_written_files: true,
        ..LegacyMigrationOptions::default()
    }
}

fn parse_args(args: &[String]) -> Result<MigrationArgs, &'static str> {
    let mut from: Option<PathBuf> = None;
    let mut data_root: Option<PathBuf> = None;
    let mut apply = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg.eq_ignore_ascii_case("--apply") {
            apply = true;
            i += 1;
            continue;
        }
        if arg.eq_ignore_ascii_case("--json") {
            json = true;
            i += 1;
            continue;
        }
        if let Some(value) = parse_option_value(args, &mut i, "--from")? {
            if from.is_some() {
                return Err("Duplicate --from option.");
            }
            from = Some(parse_absolute_path(value, "Missing or invalid --from path.")?);
            continue;
        }
        if let Some(value) = parse_option_value(args, &mut i, "--data-root")? {
            if data_root.is_some() {
                return Err("Duplicate --data-root option.");
            }
            data_root = Some(parse_absolute_path(
                value,
                "Missing or invalid --data-root path.",
            )?);
            continue;
        }
        return Err("Unknown or unexpected argument for mpt migrate.");
    }

    let from = from.ok_or("Explicit --from <abs-path> is required.")?;
    let data_root = data_root.ok_or("Explicit --data-root <abs-path> is required.")?;
    Ok(MigrationArgs {
        from,
        data_root,
        apply,
        json,
    })
}

fn parse_option_value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
) -> Result<Option<&'a str>, &'static str> {
    let current = args[*index].as_str();
    if current.eq_ignore_ascii_case(flag) {
        let value = args
            .get(*index + 1)
            .map(String::as_str)
            .ok_or("Option requires an explicit absolute path value.")?;
        *index += 2;
        return Ok(Some(value));
    }
    let prefix_len = flag.len();
    if current.len() > prefix_len
        && current.as_bytes()[..prefix_len].eq_ignore_ascii_case(flag.as_bytes())
        && current.as_bytes()[prefix_len] == b'='
    {
        *index += 1;
        return Ok(Some(&current[prefix_len + 1..]));
    }
    Ok(None)
}

fn parse_absolute_path(raw: &str, err_msg: &'static str) -> Result<PathBuf, &'static str> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(err_msg);
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err("Both --from and --data-root must be absolute paths.");
    }
    Ok(path)
}

fn validate_directory_if_present(path: &Path, role: &str) -> Result<(), &'static str> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) {
                match fs::metadata(path) {
                    Ok(target_meta) if target_meta.is_dir() => Ok(()),
                    _ => Err(not_dir_message(role)),
                }
            } else if meta.is_dir() {
                Ok(())
            } else {
                Err(not_dir_message(role))
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(inspect_failed_message(role)),
    }
}

fn not_dir_message(role: &str) -> &'static str {
    if role == "source" {
        "Refusing to migrate: source path is not a directory."
    } else {
        "Refusing to migrate: target path is not a directory."
    }
}

fn inspect_failed_message(role: &str) -> &'static str {
    if role == "source" {
        "Refusing to migrate: unable to inspect source path."
    } else {
        "Refusing to migrate: unable to inspect target path."
    }
}

fn validate_distinct_roots(from: &Path, data_root: &Path) -> Result<(), &'static str> {
    let lex_from = strip_verbatim_prefix(&normalize_lexical(from));
    let lex_target = strip_verbatim_prefix(&normalize_lexical(data_root));
    if paths_overlap(&lex_from, &lex_target) {
        return Err("Refusing to migrate: source and target paths alias or overlap.");
    }
    let resolved_from = resolve_path_with_ancestors(&lex_from)?;
    let resolved_target = resolve_path_with_ancestors(&lex_target)?;
    if paths_overlap(&resolved_from, &resolved_target) {
        return Err("Refusing to migrate: source and target paths alias or overlap.");
    }
    Ok(())
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    paths_equal(a, b) || is_within(a, b) || is_within(b, a)
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root_or_prefix = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => {
                out.push(prefix.as_os_str());
                has_root_or_prefix = true;
            }
            Component::RootDir => {
                out.push(comp.as_os_str());
                has_root_or_prefix = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !has_root_or_prefix {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn resolve_path_with_ancestors(path: &Path) -> Result<PathBuf, &'static str> {
    let mut current = normalize_lexical(path);
    for _ in 0..=MAX_SYMLINK_HOPS {
        if let Ok(canonical) = fs::canonicalize(&current) {
            return Ok(strip_verbatim_prefix(&canonical));
        }

        let mut tail = Vec::new();
        let mut probe = current.as_path();
        let mut redirected: Option<PathBuf> = None;
        let mut resolved_base: Option<PathBuf> = None;

        loop {
            if let Ok(meta) = fs::symlink_metadata(probe) {
                if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) {
                    if let Ok(target) = fs::read_link(probe) {
                        let mut next = if target.is_absolute() {
                            target
                        } else {
                            let parent = probe.parent().unwrap_or_else(|| Path::new("/"));
                            let resolved_parent =
                                fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                            resolved_parent.join(target)
                        };
                        for part in tail.into_iter().rev() {
                            next.push(part);
                        }
                        redirected = Some(normalize_lexical(&next));
                        break;
                    }
                }
                if let Ok(mut base) = fs::canonicalize(probe) {
                    for part in tail.into_iter().rev() {
                        base.push(part);
                    }
                    resolved_base = Some(strip_verbatim_prefix(&base));
                    break;
                }
            }

            let Some(name) = probe.file_name() else {
                break;
            };
            tail.push(name.to_os_string());
            let Some(parent) = probe.parent() else {
                break;
            };
            if parent.as_os_str().is_empty() {
                break;
            }
            probe = parent;
        }

        if let Some(next) = redirected {
            current = next;
            continue;
        }
        if let Some(base) = resolved_base {
            return Ok(base);
        }
        return Ok(strip_verbatim_prefix(&current));
    }
    Err("Refusing to migrate: path exceeds maximum symbolic link resolution depth.")
}

#[cfg(windows)]
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::path::Prefix;

    let mut comps = path.components();
    let Some(first) = comps.next() else {
        return path.to_path_buf();
    };
    let mut out = PathBuf::new();
    match first {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::VerbatimDisk(disk) => {
                out.push(format!("{}:", (disk as char).to_ascii_uppercase()));
            }
            Prefix::VerbatimUNC(server, share) => {
                let mut unc = OsString::from(r"\\");
                unc.push(server);
                unc.push(r"\");
                unc.push(share);
                out.push(unc);
            }
            _ => out.push(first.as_os_str()),
        },
        other => out.push(other.as_os_str()),
    }
    for comp in comps {
        out.push(comp.as_os_str());
    }
    out
}

#[cfg(not(windows))]
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    path.to_path_buf()
}

#[cfg(windows)]
fn is_windows_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}

fn try_lock_existing_target(data_root: &Path) -> Result<Option<TargetLockGuard>, &'static str> {
    let state_dir = data_root.join("state");
    match fs::symlink_metadata(&state_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) || !meta.is_dir() {
                return Err(
                    "Refusing to migrate: target state directory is invalid or a symbolic link.",
                );
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Refusing to migrate: unable to inspect target state directory."),
    }

    let lock_path = data_root.join(CORE_LOCK_RELATIVE);
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) || !meta.is_file() {
                return Err(
                    "Refusing to migrate: target lock state/rust-core.lock cannot be a symbolic link or non-file.",
                );
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Refusing to migrate: unable to inspect state/rust-core.lock."),
    }

    acquire_target_lock(data_root, false).map(Some)
}

fn acquire_target_lock(data_root: &Path, create: bool) -> Result<TargetLockGuard, &'static str> {
    let state_dir = data_root.join("state");
    if create {
        if let Ok(meta) = fs::symlink_metadata(&state_dir) {
            if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) || !meta.is_dir() {
                return Err(
                    "Refusing to migrate: target state directory is invalid or a symbolic link.",
                );
            }
        }
        fs::create_dir_all(&state_dir)
            .map_err(|_| "Failed to prepare target state directory for lock.")?;
    }

    let lock_path = data_root.join(CORE_LOCK_RELATIVE);
    if let Ok(meta) = fs::symlink_metadata(&lock_path) {
        if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) || !meta.is_file() {
            return Err(
                "Refusing to migrate: target lock state/rust-core.lock cannot be a symbolic link or non-file.",
            );
        }
    }

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(&lock_path)
        .map_err(|_| "Failed to open target lock state/rust-core.lock.")?;

    if let Err(err) = FileExt::try_lock_exclusive(&file) {
        let contended = fs2::lock_contended_error();
        if err.kind() == contended.kind()
            || (contended.raw_os_error().is_some()
                && err.raw_os_error() == contended.raw_os_error())
        {
            return Err(
                "Refusing to migrate: target profile is currently in use (state/rust-core.lock is locked).",
            );
        }
        return Err("Refusing to migrate: unable to lock target state/rust-core.lock.");
    }

    Ok(TargetLockGuard(file))
}

fn emit_output<W: Write + ?Sized, E: Write + ?Sized>(
    output: &MigrationOutput,
    json: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    if json {
        let encoded = match serde_json::to_string_pretty(output) {
            Ok(encoded) => encoded,
            Err(_) => {
                write_line_tolerant(stderr, "Failed to encode migration summary.");
                return 1;
            }
        };
        write_line_tolerant(stdout, &encoded);
        return 0;
    }

    let line = if output.mode == "apply" {
        format!(
            "mode={} sourceExists={} applied={} backupVerified={} postWriteVerified={} total={} create={} merge={} replace={} skipUnchanged={} skipConflict={} skipInvalid={} excluded={} warnings={} written={} skipped={} hasChanges={}",
            output.mode,
            output.source_exists,
            output.applied,
            output.backup_verified,
            output.post_write_verified,
            output.total_items,
            output.create_count,
            output.merge_count,
            output.replace_count,
            output.skip_unchanged_count,
            output.skip_conflict_count,
            output.skip_invalid_count,
            output.excluded_count,
            output.warning_count,
            output.written_count,
            output.skipped_count,
            output.has_changes,
        )
    } else {
        format!(
            "mode={} sourceExists={} total={} create={} merge={} replace={} skipUnchanged={} skipConflict={} skipInvalid={} excluded={} warnings={} written={} skipped={} hasChanges={}",
            output.mode,
            output.source_exists,
            output.total_items,
            output.create_count,
            output.merge_count,
            output.replace_count,
            output.skip_unchanged_count,
            output.skip_conflict_count,
            output.skip_invalid_count,
            output.excluded_count,
            output.warning_count,
            output.written_count,
            output.skipped_count,
            output.has_changes,
        )
    };
    write_line_tolerant(stdout, &line);
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn write_fixture(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn seed_legacy_fixture(root: &Path) {
        write_fixture(
            &root.join("settings/paste-image.settings.json"),
            r#"{"ModuleId":"paste-image","Revision":2,"ValuesJson":"{\"host\":\"lan\"}","UpdatedAt":"2026-01-01T00:00:00Z"}"#,
        );
        write_fixture(
            &root.join("state/shell-preferences.json"),
            r#"{"theme":"dark"}"#,
        );
        write_fixture(
            &root.join("state/dev-source-mappings.json"),
            r#"{"Enabled":true,"SyncOnRefresh":true,"Mappings":[{"Name":"dev","SourceDir":"a","TargetDir":"b"}]}"#,
        );
        write_fixture(
            &root.join("state/hostcontrol.token"),
            "super-secret-host-token",
        );
        write_fixture(
            &root.join("state/servicemanager.token"),
            "super-secret-service-token",
        );
        write_fixture(
            &root.join("state/modules/demo/data/helper.exe"),
            "MZ-fake-executable",
        );
        write_fixture(
            &root.join("state/modules/demo/data/nested.token"),
            "super-secret-nested-token",
        );
        write_fixture(&root.join("state/tools/demo/run.sh"), "#!/bin/sh\necho hi\n");
        write_fixture(&root.join("custom-tools/tool.exe"), "MZ-fake-custom-exe");
    }

    #[test]
    fn migration_preview_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy");
        let target = dir.path().join("target");
        seed_legacy_fixture(&legacy);

        let from_s = legacy.to_string_lossy().into_owned();
        let target_s = target.to_string_lossy().into_owned();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_migration(
            &vec_s(&["--from", &from_s, "--data-root", &target_s, "--json"]),
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert!(!target.exists());

        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("super-secret-host-token"));
        assert!(!text.contains("super-secret-service-token"));
        assert!(!text.contains("super-secret-nested-token"));
        assert!(!text.contains("hostcontrol.token"));
        assert!(!text.contains("dev-source-mappings"));
        assert!(!text.contains("helper.exe"));
        assert!(!text.contains(&from_s));
        assert!(!text.contains(&target_s));

        let val: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(val["mode"], "preview");
        assert_eq!(val["sourceExists"], true);
        assert_eq!(val["applied"], false);
        assert_eq!(val["hasChanges"], true);
        assert_eq!(val["writtenCount"], 0);
        assert_eq!(val["createCount"], 2);
        assert_eq!(val["skipConflictCount"], 0);

        // Preview against an existing target with a conflicting preference must not modify it.
        let existing_prefs = target.join("state/shell-preferences.json");
        write_fixture(&existing_prefs, r#"{"theme":"light"}"#);
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        let code2 = run_migration(
            &vec_s(&["--from", &from_s, "--data-root", &target_s, "--json"]),
            &mut out2,
            &mut err2,
        );
        assert_eq!(code2, 0);
        assert!(err2.is_empty());
        assert_eq!(
            fs::read_to_string(&existing_prefs).unwrap(),
            r#"{"theme":"light"}"#
        );
        assert!(!target.join(CORE_LOCK_RELATIVE).exists());
        assert!(!target.join("state/backups").exists());
        let val2: Value = serde_json::from_slice(&out2).unwrap();
        assert_eq!(val2["createCount"], 1);
        assert_eq!(val2["skipConflictCount"], 1);
    }

    #[test]
    fn rejects_missing_relative_duplicate_and_unknown_args() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from").to_string_lossy().into_owned();
        let target = dir.path().join("target").to_string_lossy().into_owned();

        let cases: &[&[&str]] = &[
            &[],
            &["--from", &from],
            &["--data-root", &target],
            &["--from", "relative/from", "--data-root", &target],
            &["--from", &from, "--data-root", "relative/target"],
            &["--from", &from, "--from", &from, "--data-root", &target],
            &["--from", &from, "--data-root", &target, "--data-root", &target],
            &["--from", &from, "--data-root", &target, "--unknown"],
            &["--from", &from, "--data-root", &target, "extra"],
            &["--from", &from, "--data-root", &target, "--apply=true"],
            &["--from", &from, "--data-root", &target, "--json=true"],
            &["--from"],
            &["--from", "   ", "--data-root", &target],
        ];
        for case in cases {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_migration(&vec_s(case), &mut out, &mut err);
            assert_eq!(code, 2, "expected exit 2 for {case:?}");
            assert!(out.is_empty(), "expected empty stdout for {case:?}");
            assert!(!err.is_empty(), "expected stderr for {case:?}");
        }

        for help_arg in ["--help", "-h"] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(run_migration(&vec_s(&[help_arg]), &mut out, &mut err), 0);
            assert!(String::from_utf8(out).unwrap().contains("mpt migrate"));
            assert!(err.is_empty());
        }
    }

    #[test]
    fn rejects_alias_and_overlapping_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();

        let root_s = root.to_string_lossy().into_owned();
        let nested_s = nested.to_string_lossy().into_owned();
        let dotdot_s = nested.join("..").to_string_lossy().into_owned();

        for (from, target) in [
            (&root_s, &root_s),
            (&dotdot_s, &root_s),
            (&root_s, &nested_s),
            (&nested_s, &root_s),
        ] {
            for apply in [false, true] {
                let mut argv = vec_s(&["--from", from, "--data-root", target]);
                if apply {
                    argv.push("--apply".to_owned());
                }
                let mut out = Vec::new();
                let mut err = Vec::new();
                assert_eq!(run_migration(&argv, &mut out, &mut err), 2);
                assert!(out.is_empty());
                assert!(!err.is_empty());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_alias_and_parent_overlap() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir_all(&target).unwrap();

        let alias = dir.path().join("alias");
        symlink(&target, &alias).unwrap();

        let missing_target = dir.path().join("missing-target");
        let dangling_alias = dir.path().join("dangling-alias");
        symlink(&missing_target, &dangling_alias).unwrap();

        let pairs = [
            (alias.clone(), target.clone()),
            (target.clone(), alias.clone()),
            (alias.join("future-sub"), target.clone()),
            (dangling_alias, missing_target),
        ];
        for (from, tgt) in pairs {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_migration(
                &vec_s(&[
                    "--from",
                    &from.to_string_lossy(),
                    "--data-root",
                    &tgt.to_string_lossy(),
                ]),
                &mut out,
                &mut err,
            );
            assert_eq!(code, 2);
            assert!(out.is_empty());
            assert!(!err.is_empty());
        }
    }

    #[test]
    fn apply_refuses_running_target_lock_while_preview_remains_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy");
        let target = dir.path().join("target");
        seed_legacy_fixture(&legacy);

        let lock_path = target.join(CORE_LOCK_RELATIVE);
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        FileExt::try_lock_exclusive(&lock).unwrap();

        let from_s = legacy.to_string_lossy().into_owned();
        let target_s = target.to_string_lossy().into_owned();

        let mut prev_out = Vec::new();
        let mut prev_err = Vec::new();
        assert_eq!(
            run_migration(
                &vec_s(&["--from", &from_s, "--data-root", &target_s, "--json"]),
                &mut prev_out,
                &mut prev_err,
            ),
            0
        );
        assert!(prev_err.is_empty());

        let mut apply_out = Vec::new();
        let mut apply_err = Vec::new();
        assert_eq!(
            run_migration(
                &vec_s(&[
                    "--from",
                    &from_s,
                    "--data-root",
                    &target_s,
                    "--apply",
                    "--json",
                ]),
                &mut apply_out,
                &mut apply_err,
            ),
            1
        );
        assert!(apply_out.is_empty());
        assert!(String::from_utf8(apply_err)
            .unwrap()
            .contains("rust-core.lock"));
        assert!(!target.join("settings/paste-image.settings.json").exists());
        assert!(!target.join("state/backups").exists());

        let _ = FileExt::unlock(&lock);
    }

    #[test]
    fn apply_keeps_conflicts_excludes_dev_exec_and_tokens_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy");
        let target = dir.path().join("target");
        seed_legacy_fixture(&legacy);
        write_fixture(&target.join("state/shell-preferences.json"), r#"{"theme":"light"}"#);

        let from_s = legacy.to_string_lossy().into_owned();
        let target_s = target.to_string_lossy().into_owned();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_migration(
            &vec_s(&[
                "--from",
                &from_s,
                "--data-root",
                &target_s,
                "--apply",
                "--json",
            ]),
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(err.is_empty());

        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("super-secret-host-token"));
        assert!(!text.contains("super-secret-service-token"));
        assert!(!text.contains("super-secret-nested-token"));
        let val: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(val["mode"], "apply");
        assert_eq!(val["applied"], true);
        assert_eq!(val["backupVerified"], true);
        assert_eq!(val["postWriteVerified"], true);
        assert_eq!(val["writtenCount"], 1);
        assert_eq!(val["createCount"], 1);
        assert_eq!(val["skipConflictCount"], 1);

        assert_eq!(
            fs::read_to_string(target.join("state/shell-preferences.json")).unwrap(),
            r#"{"theme":"light"}"#
        );
        assert!(target.join("settings/paste-image.settings.json").is_file());
        assert!(!target.join("state/dev-source-mappings.json").exists());
        assert!(!target.join("state/hostcontrol.token").exists());
        assert!(!target.join("state/servicemanager.token").exists());
        assert!(!target.join("state/modules/demo/data/helper.exe").exists());
        assert!(!target.join("state/modules/demo/data/nested.token").exists());
        assert!(!target.join("state/tools/demo/run.sh").exists());
        assert!(!target.join("custom-tools/tool.exe").exists());

        // Second apply is a strict idempotent no-op.
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        let code2 = run_migration(
            &vec_s(&[
                "--from",
                &from_s,
                "--data-root",
                &target_s,
                "--apply",
                "--json",
            ]),
            &mut out2,
            &mut err2,
        );
        assert_eq!(code2, 0);
        assert!(err2.is_empty());
        let val2: Value = serde_json::from_slice(&out2).unwrap();
        assert_eq!(val2["applied"], false);
        assert_eq!(val2["hasChanges"], false);
        assert_eq!(val2["writtenCount"], 0);
    }

    #[test]
    fn missing_source_reports_zero_changes_without_creating_target() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("does-not-exist");
        let target = dir.path().join("target");
        let from_s = legacy.to_string_lossy().into_owned();
        let target_s = target.to_string_lossy().into_owned();

        for apply in [false, true] {
            let mut argv = vec_s(&["--from", &from_s, "--data-root", &target_s, "--json"]);
            if apply {
                argv.push("--apply".to_owned());
            }
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(run_migration(&argv, &mut out, &mut err), 0);
            assert!(err.is_empty());
            assert!(!target.exists());
            let val: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(val["sourceExists"], false);
            assert_eq!(val["applied"], false);
            assert_eq!(val["hasChanges"], false);
            assert_eq!(val["writtenCount"], 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn apply_refuses_symlinked_lock_path() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy");
        let target = dir.path().join("target");
        let outside = dir.path().join("outside.txt");
        seed_legacy_fixture(&legacy);
        fs::write(&outside, "keep").unwrap();
        fs::create_dir_all(target.join("state")).unwrap();
        symlink(&outside, target.join(CORE_LOCK_RELATIVE)).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_migration(
            &vec_s(&[
                "--from",
                &legacy.to_string_lossy(),
                "--data-root",
                &target.to_string_lossy(),
                "--apply",
            ]),
            &mut out,
            &mut err,
        );
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(!err.is_empty());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        assert!(!target.join("settings/paste-image.settings.json").exists());
    }
}
