use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::error::{Result, UpdaterError};
use crate::feed::{
    DELTA_PLAN_KIND, DeltaCopyEntry, DeltaDeleteEntry, DeltaPlan, FILE_MANIFEST_KIND, FileManifest,
    FileManifestEntry,
};
use crate::hash::{constant_time_eq_ascii_ignore_case, sha256_bytes, sha256_file};
use crate::path_guard::{is_symlink_entry, normalize_relative_path, resolve_inside_root};
use crate::time::format_utc_now;

/// Resource limits enforced while extracting untrusted ZIP archives (zip-bomb guard).
#[derive(Debug, Clone, Copy)]
pub struct ExtractionLimits {
    pub max_entries: usize,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for ExtractionLimits {
    fn default() -> Self {
        Self {
            max_entries: 50_000,
            max_file_bytes: 512 * 1024 * 1024,
            max_total_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

const ZIP_EOCD_SIG: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
const ZIP_CDFH_SIG: [u8; 4] = [0x50, 0x4B, 0x01, 0x02];
const ZIP64_LOCATOR_SIG: [u8; 4] = [0x50, 0x4B, 0x06, 0x07];
const ZIP64_EOCD_SIG: [u8; 4] = [0x50, 0x4B, 0x06, 0x06];
const MAX_CENTRAL_DIR_BYTES: u64 = 64 * 1024 * 1024;
const UNIX_FILE_TYPE_MASK: u32 = 0o170000;
const UNIX_SYMLINK_TYPE: u32 = 0o120000;
const WINDOWS_REPARSE_POINT_ATTR: u32 = 0x0400;

/// Raw ZIP Central Directory metadata for one entry, inspected independently of
/// platform-specific filtering in `zip::read::ZipFile::unix_mode()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawZipEntryInfo {
    pub name: String,
    pub version_made_by_os: u8,
    pub external_attributes: u32,
}

impl RawZipEntryInfo {
    /// Upper 16 bits interpreted as POSIX `st_mode`, regardless of the creator OS byte.
    pub fn raw_unix_mode(&self) -> u32 {
        self.external_attributes >> 16
    }

    /// Lower 16 bits carrying DOS / NTFS file attribute flags.
    pub fn dos_attributes(&self) -> u16 {
        (self.external_attributes & 0xFFFF) as u16
    }

    /// Returns `true` when the raw header encodes a POSIX symlink (`S_IFLNK`) or a
    /// Windows NTFS reparse point (`FILE_ATTRIBUTE_REPARSE_POINT`).
    pub fn is_symlink_or_reparse(&self) -> bool {
        (self.raw_unix_mode() & UNIX_FILE_TYPE_MASK) == UNIX_SYMLINK_TYPE
            || (self.external_attributes & WINDOWS_REPARSE_POINT_ATTR) != 0
    }

    /// Returns `true` when the raw POSIX mode bits denote a FIFO, device node, or socket.
    pub fn is_special_unix_file(&self) -> bool {
        matches!(
            self.raw_unix_mode() & UNIX_FILE_TYPE_MASK,
            0o010000 | 0o020000 | 0o060000 | 0o140000
        )
    }
}

/// Reads raw Central Directory entry metadata directly from `zip_path`.
pub fn inspect_zip_entry_attributes(
    zip_path: &Path,
    max_entries: usize,
) -> Result<Vec<RawZipEntryInfo>> {
    let mut file = File::open(zip_path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            UpdaterError::NotFound(zip_path.to_path_buf())
        } else {
            UpdaterError::Io(err)
        }
    })?;
    parse_central_directory(&mut file, max_entries)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| UpdaterError::Archive("truncated ZIP header field (u16)".to_owned()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| UpdaterError::Archive("truncated ZIP header field (u32)".to_owned()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| UpdaterError::Archive("truncated ZIP header field (u64)".to_owned()))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn parse_central_directory(file: &mut File, max_entries: usize) -> Result<Vec<RawZipEntryInfo>> {
    let file_len = file.seek(SeekFrom::End(0))?;
    if file_len < 22 {
        return Err(UpdaterError::Archive(
            "archive is too small to contain a ZIP end-of-central-directory record".to_owned(),
        ));
    }

    let tail_len = file_len.min(22 + 65_535) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let mut eocd_idx = None;
    for i in (0..=tail.len() - 22).rev() {
        if tail[i..i + 4] != ZIP_EOCD_SIG {
            continue;
        }
        let comment_len = read_u16_le(&tail, i + 20)? as usize;
        if i + 22 + comment_len == tail.len() {
            eocd_idx = Some(i);
            break;
        }
    }
    let eocd_idx = eocd_idx.ok_or_else(|| {
        UpdaterError::Archive("missing ZIP end-of-central-directory record".to_owned())
    })?;
    let eocd_pos = tail_start + eocd_idx as u64;

    let disk_no = read_u16_le(&tail, eocd_idx + 4)?;
    let cd_disk = read_u16_le(&tail, eocd_idx + 6)?;
    if (disk_no != 0 && disk_no != u16::MAX) || (cd_disk != 0 && cd_disk != u16::MAX) {
        return Err(UpdaterError::Archive(
            "multi-disk ZIP archives are not supported".to_owned(),
        ));
    }

    let mut total_entries = u64::from(read_u16_le(&tail, eocd_idx + 10)?);
    let mut cd_size = u64::from(read_u32_le(&tail, eocd_idx + 12)?);
    let mut cd_offset = u64::from(read_u32_le(&tail, eocd_idx + 16)?);

    if total_entries == u64::from(u16::MAX)
        || cd_size == u64::from(u32::MAX)
        || cd_offset == u64::from(u32::MAX)
    {
        if eocd_pos < 20 {
            return Err(UpdaterError::Archive(
                "truncated ZIP64 end-of-central-directory locator".to_owned(),
            ));
        }
        file.seek(SeekFrom::Start(eocd_pos - 20))?;
        let mut loc = [0u8; 20];
        file.read_exact(&mut loc)?;
        if loc[0..4] != ZIP64_LOCATOR_SIG {
            return Err(UpdaterError::Archive(
                "invalid ZIP64 end-of-central-directory locator signature".to_owned(),
            ));
        }
        let zip64_offset = read_u64_le(&loc, 8)?;
        let zip64_end = zip64_offset
            .checked_add(56)
            .ok_or_else(|| UpdaterError::Archive("ZIP64 record offset overflow".to_owned()))?;
        if zip64_end > file_len {
            return Err(UpdaterError::Archive(
                "ZIP64 end-of-central-directory record lies past end of file".to_owned(),
            ));
        }
        file.seek(SeekFrom::Start(zip64_offset))?;
        let mut z64 = [0u8; 56];
        file.read_exact(&mut z64)?;
        if z64[0..4] != ZIP64_EOCD_SIG {
            return Err(UpdaterError::Archive(
                "invalid ZIP64 end-of-central-directory signature".to_owned(),
            ));
        }
        total_entries = read_u64_le(&z64, 32)?;
        cd_size = read_u64_le(&z64, 40)?;
        cd_offset = read_u64_le(&z64, 48)?;
    }

    if total_entries > max_entries as u64 {
        return Err(UpdaterError::Archive(format!(
            "archive has {total_entries} entries, exceeding limit {max_entries}"
        )));
    }
    if cd_size > MAX_CENTRAL_DIR_BYTES {
        return Err(UpdaterError::Archive(format!(
            "central directory size {cd_size} exceeds safety cap {MAX_CENTRAL_DIR_BYTES}"
        )));
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| UpdaterError::Archive("ZIP central directory range overflow".to_owned()))?;
    if cd_end > file_len {
        return Err(UpdaterError::Archive(
            "ZIP central directory extends past end of file".to_owned(),
        ));
    }

    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)?;
    file.seek(SeekFrom::Start(0))?;

    let mut entries = Vec::with_capacity(total_entries as usize);
    let mut pos = 0usize;
    for index in 0..total_entries {
        if pos + 46 > cd.len() || cd[pos..pos + 4] != ZIP_CDFH_SIG {
            return Err(UpdaterError::Archive(format!(
                "corrupt ZIP central directory header at entry {index}"
            )));
        }
        let version_made_by = read_u16_le(&cd, pos + 4)?;
        let name_len = read_u16_le(&cd, pos + 28)? as usize;
        let extra_len = read_u16_le(&cd, pos + 30)? as usize;
        let comment_len = read_u16_le(&cd, pos + 32)? as usize;
        let external_attributes = read_u32_le(&cd, pos + 38)?;

        let name_start = pos + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| UpdaterError::Archive("ZIP entry name length overflow".to_owned()))?;
        let next_pos = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| UpdaterError::Archive("ZIP entry header length overflow".to_owned()))?;
        if next_pos > cd.len() {
            return Err(UpdaterError::Archive(format!(
                "truncated ZIP central directory entry {index}"
            )));
        }

        let name = String::from_utf8_lossy(&cd[name_start..name_end]).into_owned();
        entries.push(RawZipEntryInfo {
            name,
            version_made_by_os: (version_made_by >> 8) as u8,
            external_attributes,
        });
        pos = next_pos;
    }

    Ok(entries)
}

fn check_no_file_ancestor_collision(seen_files: &BTreeSet<String>, fold_key: &str) -> Result<()> {
    let mut cursor = fold_key;
    while let Some(slash) = cursor.rfind('/') {
        let ancestor = &cursor[..slash];
        if seen_files.contains(ancestor) {
            return Err(UpdaterError::Archive(format!(
                "archive entry '{fold_key}' collides with file ancestor '{ancestor}'"
            )));
        }
        cursor = ancestor;
    }
    Ok(())
}

fn check_no_file_descendant_collision(
    seen_dirs: &BTreeSet<String>,
    seen_files: &BTreeSet<String>,
    fold_key: &str,
) -> Result<()> {
    if seen_dirs.contains(fold_key) {
        return Err(UpdaterError::Archive(format!(
            "archive entry '{fold_key}' collides with an existing directory"
        )));
    }
    let prefix = format!("{fold_key}/");
    if seen_files
        .iter()
        .chain(seen_dirs.iter())
        .any(|existing| existing.starts_with(&prefix))
    {
        return Err(UpdaterError::Archive(format!(
            "archive file '{fold_key}' collides with a nested entry"
        )));
    }
    Ok(())
}

/// Safely extracts a ZIP archive into `dest_dir`, rejecting:
/// - zip-slip paths (`..`, leading slashes, drive prefixes, reserved names)
/// - symlink, reparse-point, and special Unix file entries (checked via both
///   `entry.unix_mode()` and raw Central Directory attributes across all platforms)
/// - case-insensitive duplicate and file/directory ancestor collisions
/// - entries exceeding per-file, total, or entry-count limits (pre-checked and stream-enforced)
///
/// Validates the entire central directory before creating any files in `dest_dir`, and cleans
/// up any files created during extraction if a streaming write or limit check fails.
pub fn extract_zip_safely(
    zip_path: &Path,
    dest_dir: &Path,
    limits: ExtractionLimits,
) -> Result<usize> {
    if is_symlink_entry(dest_dir) {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to extract into symbolic link directory '{}'",
            dest_dir.display()
        )));
    }

    let mut file = File::open(zip_path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            UpdaterError::NotFound(zip_path.to_path_buf())
        } else {
            UpdaterError::Io(err)
        }
    })?;
    let cd_entries = parse_central_directory(&mut file, limits.max_entries)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|err| UpdaterError::Archive(format!("cannot open zip archive: {err}")))?;

    if archive.len() > limits.max_entries {
        return Err(UpdaterError::Archive(format!(
            "archive has {} entries, exceeding limit {}",
            archive.len(),
            limits.max_entries
        )));
    }
    if cd_entries.len() != archive.len() {
        return Err(UpdaterError::Archive(format!(
            "ZIP central directory count ({}) disagrees with archive count ({})",
            cd_entries.len(),
            archive.len()
        )));
    }

    // Pass 1: Validate every entry before mutating `dest_dir`.
    let mut seen_files = BTreeSet::new();
    let mut seen_dirs = BTreeSet::new();
    let mut declared_total = 0u64;
    let mut plan: Vec<(usize, String, bool)> = Vec::with_capacity(archive.len());

    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|err| UpdaterError::Archive(format!("zip entry {index} error: {err}")))?;
        let cd_attr = &cd_entries[index];

        if cd_attr.is_symlink_or_reparse()
            || entry
                .unix_mode()
                .is_some_and(|mode| (mode & UNIX_FILE_TYPE_MASK) == UNIX_SYMLINK_TYPE)
        {
            return Err(UpdaterError::UnsafePath(format!(
                "archive contains forbidden symlink entry '{}'",
                entry.name()
            )));
        }
        if cd_attr.is_special_unix_file()
            || entry.unix_mode().is_some_and(|mode| {
                matches!(
                    mode & UNIX_FILE_TYPE_MASK,
                    0o010000 | 0o020000 | 0o060000 | 0o140000
                )
            })
        {
            return Err(UpdaterError::UnsafePath(format!(
                "archive contains forbidden special file entry '{}'",
                entry.name()
            )));
        }

        let raw_orig = entry.name();
        if raw_orig.contains('\0') {
            return Err(UpdaterError::UnsafePath(format!(
                "archive entry contains NUL byte: {raw_orig:?}"
            )));
        }
        let raw_name = raw_orig.replace('\\', "/");
        if raw_name.is_empty() {
            continue;
        }
        if raw_name.starts_with('/') || raw_name.contains(':') {
            return Err(UpdaterError::UnsafePath(format!(
                "archive entry uses forbidden absolute or drive-qualified path '{raw_orig}'"
            )));
        }
        let is_dir = raw_name.ends_with('/') || entry.is_dir();
        let trimmed = raw_name.trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let safe_rel = normalize_relative_path(trimmed)?;
        let fold_key = safe_rel.to_ascii_lowercase();
        let _ = resolve_inside_root(dest_dir, &safe_rel)?;

        if is_dir {
            if seen_files.contains(&fold_key) {
                return Err(UpdaterError::Archive(format!(
                    "archive entry '{safe_rel}' collides with an existing file"
                )));
            }
            check_no_file_ancestor_collision(&seen_files, &fold_key)?;
            seen_dirs.insert(fold_key);
            plan.push((index, safe_rel, true));
            continue;
        }

        check_no_file_ancestor_collision(&seen_files, &fold_key)?;
        check_no_file_descendant_collision(&seen_dirs, &seen_files, &fold_key)?;
        if !seen_files.insert(fold_key) {
            return Err(UpdaterError::Archive(format!(
                "archive contains duplicate or colliding entry '{safe_rel}'"
            )));
        }
        if entry.size() > limits.max_file_bytes {
            return Err(UpdaterError::Archive(format!(
                "entry '{safe_rel}' declares {} bytes, exceeding limit {}",
                entry.size(),
                limits.max_file_bytes
            )));
        }
        declared_total = declared_total.saturating_add(entry.size());
        if declared_total > limits.max_total_bytes {
            return Err(UpdaterError::Archive(format!(
                "archive declares {declared_total} total bytes, exceeding limit {}",
                limits.max_total_bytes
            )));
        }

        plan.push((index, safe_rel, false));
    }

    // Pass 2: Extract validated entries with streaming byte limits and rollback on failure.
    fs::create_dir_all(dest_dir)?;
    let mut created_files: Vec<std::path::PathBuf> = Vec::new();
    let mut extracted_files = 0usize;
    let mut total_written = 0u64;

    let extract_res = (|| -> Result<usize> {
        for (index, safe_rel, is_dir) in plan {
            let mut entry = archive
                .by_index(index)
                .map_err(|err| UpdaterError::Archive(format!("zip entry {index} error: {err}")))?;
            let target = resolve_inside_root(dest_dir, &safe_rel)?;

            if is_dir {
                fs::create_dir_all(&target)?;
                continue;
            }

            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }

            let remaining_total = limits.max_total_bytes.saturating_sub(total_written);
            let read_cap = limits.max_file_bytes.min(remaining_total).saturating_add(1);
            let mut out = File::create(&target)?;
            created_files.push(target.clone());
            let written = io::copy(&mut entry.by_ref().take(read_cap), &mut out)?;
            out.sync_all()?;

            if written > limits.max_file_bytes {
                return Err(UpdaterError::Archive(format!(
                    "entry '{safe_rel}' exceeded per-file byte limit {}",
                    limits.max_file_bytes
                )));
            }
            total_written = total_written.saturating_add(written);
            if total_written > limits.max_total_bytes {
                return Err(UpdaterError::Archive(format!(
                    "archive exceeded total extracted byte limit {}",
                    limits.max_total_bytes
                )));
            }

            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let safe_mode = mode & 0o755;
                if safe_mode != 0 {
                    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(safe_mode));
                }
            }

            extracted_files += 1;
        }
        Ok(extracted_files)
    })();

    if extract_res.is_err() {
        for path in created_files.iter().rev() {
            let _ = fs::remove_file(path);
        }
    }

    extract_res
}

/// Builds a deterministic OTA `FileManifest` for all ordinary files under `root`,
/// skipping symlinks and excluded relative-path patterns.
pub fn build_file_manifest(
    root: &Path,
    product: &str,
    version: &str,
    excludes: &[&str],
) -> Result<FileManifest> {
    if !root.is_dir() {
        return Err(UpdaterError::NotFound(root.to_path_buf()));
    }

    let mut files = Vec::new();
    collect_files_recursive(root, root, excludes, &mut files)?;
    files.sort_by(|a, b| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()));
    let total_bytes = files.iter().map(|f| f.length).sum();

    Ok(FileManifest {
        schema_version: 1,
        kind: FILE_MANIFEST_KIND.to_owned(),
        product: product.to_owned(),
        version: version.to_owned(),
        generated_at_utc: format_utc_now(),
        file_count: files.len(),
        total_bytes,
        files,
    })
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    excludes: &[&str],
    out: &mut Vec<FileManifestEntry>,
) -> Result<()> {
    let mut entries = fs::read_dir(dir)?
        .collect::<std::result::Result<Vec<_>, io::Error>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        if is_symlink_entry(&path) {
            continue;
        }
        let rel_path = path
            .strip_prefix(root)
            .map_err(|_| UpdaterError::UnsafePath(format!("escaped root: {}", path.display())))?;
        let rel = normalize_relative_path(&rel_path.to_string_lossy())?;
        if is_excluded(&rel, excludes) {
            continue;
        }
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_files_recursive(root, &path, excludes, out)?;
        } else if meta.is_file() {
            let (length, sha256) = sha256_file(&path)?;
            out.push(FileManifestEntry {
                path: rel,
                length,
                sha256,
            });
        }
    }
    Ok(())
}

fn is_excluded(relative: &str, patterns: &[&str]) -> bool {
    let lower = relative.to_ascii_lowercase();
    for pattern in patterns {
        let pat = pattern.replace('\\', "/").to_ascii_lowercase();
        if wildcard_match(&pat, &lower) {
            return true;
        }
    }
    false
}

/// Simple `*` glob matching (case-normalized by caller).
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_idx = Some(pi);
            pi += 1;
            match_idx = ti;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Creates a delta OTA `.zip` package from `source_root` + `source_manifest` against
/// `target_manifest`, matching `scripts/new-ota-delta-package.ps1`.
/// Returns `(package_sha256, DeltaPlan)`.
pub fn create_delta_zip(
    source_root: &Path,
    source_manifest: &FileManifest,
    target_manifest: &FileManifest,
    output_zip: &Path,
    protected_paths: &[&str],
    allow_deletes: bool,
) -> Result<(String, DeltaPlan)> {
    if !source_manifest
        .product
        .eq_ignore_ascii_case(&target_manifest.product)
    {
        return Err(UpdaterError::InvalidManifest(
            "source and target manifests describe different products".to_owned(),
        ));
    }

    let source_json = serde_json::to_vec_pretty(source_manifest)?;
    let target_json = serde_json::to_vec_pretty(target_manifest)?;
    let source_manifest_sha256 = sha256_bytes(&source_json);
    let target_manifest_sha256 = sha256_bytes(&target_json);

    let mut target_map: BTreeMap<String, &FileManifestEntry> = BTreeMap::new();
    for entry in &target_manifest.files {
        let rel = normalize_relative_path(&entry.path)?;
        target_map.insert(rel.to_ascii_lowercase(), entry);
    }
    let mut source_keys = BTreeSet::new();
    let mut protected = BTreeSet::new();
    for path in protected_paths {
        protected.insert(normalize_relative_path(path)?.to_ascii_lowercase());
    }

    let mut copy_entries = Vec::new();
    let mut unchanged_count = 0usize;
    for src in &source_manifest.files {
        let rel = normalize_relative_path(&src.path)?;
        let key = rel.to_ascii_lowercase();
        source_keys.insert(key.clone());

        if let Some(tgt) = target_map.get(&key)
            && tgt.length == src.length
            && constant_time_eq_ascii_ignore_case(&tgt.sha256, &src.sha256)
        {
            unchanged_count += 1;
            continue;
        }

        let (operation, target_length, target_sha256) = match target_map.get(&key) {
            Some(tgt) => ("replace", Some(tgt.length), Some(tgt.sha256.to_ascii_lowercase())),
            None => ("add", None, None),
        };
        copy_entries.push(DeltaCopyEntry {
            operation: operation.to_owned(),
            path: rel,
            length: src.length,
            sha256: src.sha256.to_ascii_lowercase(),
            target_length,
            target_sha256,
        });
    }

    let mut delete_entries = Vec::new();
    if allow_deletes {
        for tgt in &target_manifest.files {
            let rel = normalize_relative_path(&tgt.path)?;
            let key = rel.to_ascii_lowercase();
            if source_keys.contains(&key) || protected.contains(&key) {
                continue;
            }
            delete_entries.push(DeltaDeleteEntry {
                path: rel,
                target_length: tgt.length,
                target_sha256: tgt.sha256.to_ascii_lowercase(),
            });
        }
    }

    let changed_bytes = copy_entries.iter().map(|c| c.length).sum();
    let plan = DeltaPlan {
        schema_version: 1,
        kind: DELTA_PLAN_KIND.to_owned(),
        product: source_manifest.product.clone(),
        source_version: source_manifest.version.clone(),
        target_version: target_manifest.version.clone(),
        created_at_utc: format_utc_now(),
        source_manifest_sha256,
        target_manifest_sha256,
        unchanged_count,
        copy_count: copy_entries.len(),
        delete_count: delete_entries.len(),
        changed_bytes,
        copy: copy_entries,
        delete: delete_entries,
    };

    if let Some(parent) = output_zip.parent() {
        fs::create_dir_all(parent)?;
    }
    let out_file = File::create(output_zip)?;
    let mut writer = ZipWriter::new(out_file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    writer
        .start_file("ota-plan.json", options)
        .map_err(|err| UpdaterError::Archive(err.to_string()))?;
    writer.write_all(&serde_json::to_vec_pretty(&plan)?)?;

    writer
        .start_file("source-manifest.json", options)
        .map_err(|err| UpdaterError::Archive(err.to_string()))?;
    writer.write_all(&source_json)?;

    for entry in &plan.copy {
        let src_path = resolve_inside_root(source_root, &entry.path)?;
        let (actual_len, actual_sha) = sha256_file(&src_path)?;
        if actual_len != entry.length || !constant_time_eq_ascii_ignore_case(&actual_sha, &entry.sha256)
        {
            return Err(UpdaterError::IntegrityMismatch {
                path: entry.path.clone(),
                detail: "source file changed after its manifest was generated".to_owned(),
            });
        }
        writer
            .start_file(format!("payload/{}", entry.path), options)
            .map_err(|err| UpdaterError::Archive(err.to_string()))?;
        let mut src_file = File::open(&src_path)?;
        io::copy(&mut src_file, &mut writer)?;
    }

    writer
        .finish()
        .map_err(|err| UpdaterError::Archive(err.to_string()))?;
    let (_, zip_sha256) = sha256_file(output_zip)?;
    Ok((zip_sha256, plan))
}

/// Writes a full directory tree into a ZIP archive with deterministic entry order.
pub fn write_directory_zip(source_dir: &Path, output_zip: &Path) -> Result<(u64, String)> {
    if !source_dir.is_dir() {
        return Err(UpdaterError::NotFound(source_dir.to_path_buf()));
    }
    if let Some(parent) = output_zip.parent() {
        fs::create_dir_all(parent)?;
    }
    let out_file = File::create(output_zip)?;
    let mut writer = ZipWriter::new(out_file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let mut files = Vec::new();
    collect_files_recursive(source_dir, source_dir, &[], &mut files)?;
    files.sort_by(|a, b| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()));

    for entry in files {
        let path = resolve_inside_root(source_dir, &entry.path)?;
        writer
            .start_file(&entry.path, options)
            .map_err(|err| UpdaterError::Archive(err.to_string()))?;
        let mut input = File::open(path)?;
        io::copy(&mut input, &mut writer)?;
    }

    writer
        .finish()
        .map_err(|err| UpdaterError::Archive(err.to_string()))?;
    sha256_file(output_zip)
}
