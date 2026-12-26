//! Atomic same-directory file replacement, corrupt-file preservation, and JSON/JSONL helpers.
//!
//! Matches the reliability semantics of `SettingsStore.AtomicWrite`,
//! `ModuleStateStore.MoveTempIntoPlace`, `ShellToolPreferencesStore.UpdateAsync`,
//! and `LogRouter.ReadTailLines`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{Result, StorageError};
use crate::timestamp::unique_hex_id;

const MAX_REPLACE_ATTEMPTS: u32 = 5;
const MAX_APPEND_ATTEMPTS: u32 = 8;
const TAIL_SCAN_CHUNK_BYTES: usize = 8192;

struct TempFileGuard {
    path: PathBuf,
    committed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.committed && self.path.exists() {
            // Best-effort cleanup so the primary error is never masked.
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Write `bytes` to `path` via a synced temp file in the same directory and
/// atomic replacement (`ReplaceFileW` on Windows, `rename` + directory `fsync`
/// on Unix).
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| {
        StorageError::invalid_data(path, "target path has no parent directory.")
    })?;
    fs::create_dir_all(parent).map_err(|source| StorageError::io(parent, source))?;

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| StorageError::invalid_data(path, "target path has no file name."))?;

    let (temp_path, mut temp_file) = create_unique_temp_file(parent, &file_name)?;
    let mut guard = TempFileGuard::new(temp_path.clone());

    temp_file
        .write_all(bytes)
        .and_then(|()| temp_file.sync_all())
        .map_err(|source| StorageError::io(&temp_path, source))?;
    drop(temp_file);

    #[cfg(unix)]
    copy_unix_permissions_best_effort(path, &temp_path);

    let mut last_err: Option<io::Error> = None;
    for attempt in 1..=MAX_REPLACE_ATTEMPTS {
        if !temp_path.exists() {
            write_and_sync_file(&temp_path, bytes)
                .map_err(|source| StorageError::io(&temp_path, source))?;
            #[cfg(unix)]
            copy_unix_permissions_best_effort(path, &temp_path);
        }

        match replace_file_atomic(&temp_path, path) {
            Ok(()) => {
                guard.commit();
                sync_parent_dir(parent).map_err(|source| StorageError::io(parent, source))?;
                return Ok(());
            }
            Err(err) => {
                let retriable = is_retriable_atomic_error(&err);
                last_err = Some(err);
                if retriable && attempt < MAX_REPLACE_ATTEMPTS {
                    thread::sleep(Duration::from_millis(25 * u64::from(attempt)));
                    continue;
                }
                break;
            }
        }
    }

    Err(StorageError::io(
        path,
        last_err.unwrap_or_else(|| io::Error::other("atomic replace failed")),
    ))
}

/// Write UTF-8 text (without BOM) atomically to `path`.
pub fn atomic_write_str(path: &Path, content: &str) -> Result<()> {
    atomic_write_bytes(path, content.as_bytes())
}

/// Serialize `value` as pretty-printed UTF-8 JSON (matching `.NET` `WriteIndented = true`)
/// and write it atomically to `path`.
pub fn atomic_write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|source| StorageError::json(path, source))?;
    atomic_write_bytes(path, &bytes)
}

/// Serialize `value` as compact single-line UTF-8 JSON and write it atomically to `path`.
pub fn atomic_write_json_compact<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|source| StorageError::json(path, source))?;
    atomic_write_bytes(path, &bytes)
}

/// Read UTF-8 text strictly from `path`, stripping a leading UTF-8 BOM only at offset 0.
/// Returns `Ok(None)` if the file does not exist.
pub fn read_text_utf8_strip_bom(path: &Path) -> Result<Option<String>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(StorageError::io(path, source)),
    };
    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let text = std::str::from_utf8(slice).map_err(|err| {
        StorageError::invalid_data(path, format!("file is not valid UTF-8: {err}"))
    })?;
    Ok(Some(text.to_owned()))
}

/// Read and deserialize a JSON file, returning `Ok(None)` if the file does not exist.
/// Leading UTF-8 BOM is tolerated and stripped.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let Some(text) = read_text_utf8_strip_bom(path)? else {
        return Ok(None);
    };
    let value = serde_json::from_str(&text).map_err(|source| StorageError::json(path, source))?;
    Ok(Some(value))
}

/// Copy an unreadable/corrupt file to `{file_name}.unreadable-{hex32}` in the same
/// directory, leaving the original bytes untouched. Returns `Ok(None)` if `path`
/// does not exist.
///
/// Matches the preservation convention of `ShellToolPreferencesStore.UpdateAsync`.
pub fn preserve_unreadable_copy(path: &Path) -> Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| {
        StorageError::invalid_data(path, "corrupt file path has no parent directory.")
    })?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| StorageError::invalid_data(path, "corrupt file path has no file name."))?;

    let backup_path = parent.join(format!("{file_name}.unreadable-{}", unique_hex_id()));
    let mut source = File::open(path).map_err(|source| StorageError::io(path, source))?;
    let mut bytes = Vec::new();
    source
        .read_to_end(&mut bytes)
        .map_err(|source| StorageError::io(path, source))?;
    atomic_write_bytes(&backup_path, &bytes)?;
    Ok(Some(backup_path))
}

/// Append a single compact JSON line (terminated by `\n`) to `path`, retrying
/// transient sharing/lock errors up to 8 times with linear 10ms backoff
/// (matching `LogRouter.AppendLine`).
pub fn append_jsonl<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let mut line = serde_json::to_vec(value).map_err(|source| StorageError::json(path, source))?;
    line.push(b'\n');
    append_raw_line(path, &line)
}

/// Append pre-encoded line bytes (which should end with `\n`) to `path`.
pub(crate) fn append_raw_line(path: &Path, line: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| {
        StorageError::invalid_data(path, "JSONL path has no parent directory.")
    })?;
    fs::create_dir_all(parent).map_err(|source| StorageError::io(parent, source))?;

    let mut last_err: Option<io::Error> = None;
    for attempt in 1..=MAX_APPEND_ATTEMPTS {
        let res = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| {
                file.write_all(line)?;
                file.flush()
            });
        match res {
            Ok(()) => return Ok(()),
            Err(err) => {
                let retriable = is_retriable_atomic_error(&err);
                last_err = Some(err);
                if retriable && attempt < MAX_APPEND_ATTEMPTS {
                    thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
                    continue;
                }
                break;
            }
        }
    }

    Err(StorageError::io(
        path,
        last_err.unwrap_or_else(|| io::Error::other("JSONL append failed")),
    ))
}

/// Write a slice of items as compact JSONL lines atomically to `path`.
pub fn write_jsonl_atomic<T: Serialize>(path: &Path, items: &[T]) -> Result<()> {
    let mut buf = Vec::new();
    for item in items {
        serde_json::to_writer(&mut buf, item).map_err(|source| StorageError::json(path, source))?;
        buf.push(b'\n');
    }
    atomic_write_bytes(path, &buf)
}

/// Read and strictly parse all non-blank lines from a JSONL file.
/// Returns `Ok(Vec::new())` if the file does not exist.
pub fn read_jsonl<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    let Some(text) = read_text_utf8_strip_bom(path)? else {
        return Ok(Vec::new());
    };
    let mut items = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let item = serde_json::from_str(line).map_err(|source| {
            StorageError::invalid_data(
                path,
                format!("JSONL parse error on line {}: {source}", idx + 1),
            )
        })?;
        items.push(item);
    }
    Ok(items)
}

/// Result of a lossy JSONL read that preserves valid entries while reporting
/// corrupt lines explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonlReadReport<T> {
    pub items: Vec<T>,
    pub skipped_corrupt_lines: usize,
    pub corrupt_line_numbers: Vec<usize>,
}

/// Read a JSONL file, skipping malformed lines while recording their 1-based line numbers.
/// Returns an empty report if the file does not exist.
pub fn read_jsonl_lossy<T: DeserializeOwned>(path: &Path) -> Result<JsonlReadReport<T>> {
    let Some(text) = read_text_utf8_strip_bom(path)? else {
        return Ok(JsonlReadReport {
            items: Vec::new(),
            skipped_corrupt_lines: 0,
            corrupt_line_numbers: Vec::new(),
        });
    };
    let mut items = Vec::new();
    let mut corrupt_line_numbers = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<T>(line) {
            Ok(item) => items.push(item),
            Err(_) => corrupt_line_numbers.push(idx + 1),
        }
    }
    Ok(JsonlReadReport {
        items,
        skipped_corrupt_lines: corrupt_line_numbers.len(),
        corrupt_line_numbers,
    })
}

/// Read up to the last `limit` lines from `path` using a single file handle and
/// reverse-scan seeking (matching `LogRouter.ReadTailLines`).
/// Returns `Ok(Vec::new())` if the file does not exist or `limit == 0`.
pub fn read_tail_lines(path: &Path, limit: usize) -> Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut file = match open_shared_read(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(StorageError::io(path, source)),
    };
    read_tail_lines_from_file(&mut file, limit)
        .map_err(|source| StorageError::io(path, source))
}

/// Read up to the last `limit` lines from an open seekable file handle.
///
/// Mirrors `LogRouter.ReadTailLines`:
/// - Treats CRLF (including across 8 KiB chunk boundaries) as a single delimiter.
/// - Does not treat a final trailing delimiter as an extra empty line.
/// - Strips a UTF-8 BOM only at offset 0 (preserving `\u{FEFF}` on later lines).
/// - Falls back to offset 0 for UTF-16/UTF-32 BOMs or concurrent truncation.
pub fn read_tail_lines_from_file(file: &mut File, limit: usize) -> io::Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let length = file.metadata()?.len();
    if length == 0 {
        return Ok(Vec::new());
    }

    let mut offset = find_tail_offset(file, length, limit)?;
    if file.metadata()?.len() < length {
        offset = 0;
    }

    let lines = read_lines_from_offset(file, offset, limit)?;
    if offset > 0 && file.metadata()?.len() < length {
        return read_lines_from_offset(file, 0, limit);
    }
    Ok(lines)
}

fn find_tail_offset(file: &mut File, length: u64, limit: usize) -> io::Result<u64> {
    let mut prefix = [0u8; 4];
    file.seek(SeekFrom::Start(0))?;
    if length < 4 || !read_exact_bool(file, &mut prefix)? {
        return Ok(0);
    }
    // UTF-16LE, UTF-16BE, UTF-32LE, and UTF-32BE BOMs require decoding from offset 0.
    if (prefix[0] == 0xFF && prefix[1] == 0xFE)
        || (prefix[0] == 0xFE && prefix[1] == 0xFF)
        || prefix == [0x00, 0x00, 0xFE, 0xFF]
    {
        return Ok(0);
    }

    let mut buffer = [0u8; TAIL_SCAN_CHUNK_BYTES];
    let mut position = length;
    let mut delimiters = 0usize;
    let mut next_byte = 0u8;

    while position > 0 {
        let count = (position.min(TAIL_SCAN_CHUNK_BYTES as u64)) as usize;
        position -= count as u64;
        file.seek(SeekFrom::Start(position))?;
        if !read_exact_bool(file, &mut buffer[..count])? {
            return Ok(0);
        }

        for index in (0..count).rev() {
            let current = buffer[index];
            let abs_pos = position + index as u64;
            let is_delimiter = current == b'\n' || (current == b'\r' && next_byte != b'\n');
            if is_delimiter && abs_pos != length - 1 {
                delimiters += 1;
                if delimiters == limit {
                    return Ok(abs_pos + 1);
                }
            }
            next_byte = current;
        }
    }

    Ok(0)
}

fn read_lines_from_offset(file: &mut File, start: u64, limit: usize) -> io::Result<Vec<String>> {
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;

    let text = if start == 0 {
        decode_text_from_start(&bytes)
    } else {
        // Never strip U+FEFF inside the middle of a file.
        String::from_utf8_lossy(&bytes).into_owned()
    };

    let mut lines = split_stream_lines(&text);
    if lines.len() > limit {
        lines.drain(..lines.len() - limit);
    }
    Ok(lines)
}

fn decode_text_from_start(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE, 0x00, 0x00]) {
        return decode_utf32(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0x00, 0x00, 0xFE, 0xFF]) {
        return decode_utf32(rest, false);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, false);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let u = if little_endian {
            u16::from_le_bytes([pair[0], pair[1]])
        } else {
            u16::from_be_bytes([pair[0], pair[1]])
        };
        units.push(u);
    }
    String::from_utf16_lossy(&units)
}

fn decode_utf32(bytes: &[u8], little_endian: bool) -> String {
    let mut out = String::with_capacity(bytes.len() / 4);
    for quad in bytes.chunks_exact(4) {
        let code = if little_endian {
            u32::from_le_bytes([quad[0], quad[1], quad[2], quad[3]])
        } else {
            u32::from_be_bytes([quad[0], quad[1], quad[2], quad[3]])
        };
        out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    out
}

/// Split lines matching .NET `StreamReader.ReadLine()`: accepts `\n`, `\r\n`, and
/// lone `\r`, and omits an empty line after a final trailing delimiter.
fn split_stream_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut line_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(text[line_start..i].to_owned());
                i += 1;
                line_start = i;
            }
            b'\r' => {
                lines.push(text[line_start..i].to_owned());
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                line_start = i;
            }
            _ => i += 1,
        }
    }
    if line_start < bytes.len() {
        lines.push(text[line_start..].to_owned());
    }
    lines
}

fn read_exact_bool(file: &mut File, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            return Ok(false);
        }
        filled += n;
    }
    Ok(true)
}

fn create_unique_temp_file(parent: &Path, file_name: &str) -> Result<(PathBuf, File)> {
    for _ in 0..4 {
        let temp_path = parent.join(format!("{file_name}.{}.tmp", unique_hex_id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(StorageError::io(&temp_path, source)),
        }
    }
    Err(StorageError::io(
        parent,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file",
        ),
    ))
}

fn write_and_sync_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn is_retriable_atomic_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        if let Some(code) = err.raw_os_error() {
            return matches!(code, 5 | 32 | 33 | 1175 | 1176 | 1177);
        }
    }
    false
}

#[cfg(unix)]
fn copy_unix_permissions_best_effort(existing: &Path, temp: &Path) {
    if let Ok(meta) = fs::metadata(existing) {
        let _ = fs::set_permissions(temp, meta.permissions());
    }
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) -> io::Result<()> {
    let dir = File::open(parent)?;
    match dir.sync_all() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::InvalidInput => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn replace_file_atomic(temp_path: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(temp_path, destination)
}

#[cfg(windows)]
fn replace_file_atomic(temp_path: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const REPLACEFILE_IGNORE_MERGE_ERRORS: u32 = 0x0000_0002;
    const REPLACEFILE_IGNORE_ACL_ERRORS: u32 = 0x0000_0004;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ReplaceFileW(
            lp_replaced_file_name: *const u16,
            lp_replacement_file_name: *const u16,
            lp_backup_file_name: *const u16,
            dw_replace_flags: u32,
            lp_exclude: *mut core::ffi::c_void,
            lp_reserved: *mut core::ffi::c_void,
        ) -> i32;
    }

    if !destination.exists() {
        return fs::rename(temp_path, destination);
    }

    let dest_w: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let temp_w: Vec<u16> = temp_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: both path buffers are NUL-terminated UTF-16 slices that outlive
    // the synchronous ReplaceFileW call; optional pointers are null.
    let ok = unsafe {
        ReplaceFileW(
            dest_w.as_ptr(),
            temp_w.as_ptr(),
            std::ptr::null(),
            REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_IGNORE_ACL_ERRORS,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        return Ok(());
    }

    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) && !destination.exists() {
        return fs::rename(temp_path, destination);
    }
    Err(err)
}

#[cfg(not(any(unix, windows)))]
fn replace_file_atomic(temp_path: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(temp_path, destination)
}

#[cfg(windows)]
fn open_shared_read(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;

    // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE matches LogRouter.Tail.
    OpenOptions::new().read(true).share_mode(0x7).open(path)
}

#[cfg(not(windows))]
fn open_shared_read(path: &Path) -> io::Result<File> {
    File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-atomic-{label}-{}",
                unique_hex_id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp_files() {
        let dir = TestDir::new("replace");
        let target = dir.0.join("sample.json");

        atomic_write_str(&target, r#"{"v":1}"#).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"v":1}"#);

        atomic_write_str(&target, r#"{"v":2}"#).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"v":2}"#);

        let entries: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["sample.json"]);
    }

    #[test]
    fn preserve_unreadable_copy_keeps_exact_bytes() {
        let dir = TestDir::new("preserve");
        let target = dir.0.join("broken.json");
        let raw = b"{not-json\xff\xfe";
        fs::write(&target, raw).unwrap();

        let copy = preserve_unreadable_copy(&target).unwrap().unwrap();
        assert!(copy.file_name().unwrap().to_string_lossy().starts_with("broken.json.unreadable-"));
        assert_eq!(fs::read(&copy).unwrap(), raw);
        assert_eq!(fs::read(&target).unwrap(), raw);
    }

    #[test]
    fn read_tail_lines_handles_crlf_bom_and_chunk_boundaries() {
        let dir = TestDir::new("tail");
        let path = dir.0.join("log.jsonl");

        let mut content = Vec::from([0xEFu8, 0xBB, 0xBF]);
        content.extend_from_slice(b"first\r\n");
        let pad = "x".repeat(TAIL_SCAN_CHUNK_BYTES);
        content.extend_from_slice(pad.as_bytes());
        content.extend_from_slice(b"\r\n");
        content.extend_from_slice("\u{FEFF}middle-bom\r\n".as_bytes());
        content.extend_from_slice(b"last\r\n");
        fs::write(&path, content).unwrap();

        let tail = read_tail_lines(&path, 2).unwrap();
        assert_eq!(tail, vec!["\u{FEFF}middle-bom", "last"]);

        let all = read_tail_lines(&path, 10).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0], "first");
        assert_eq!(all[2], "\u{FEFF}middle-bom");
        assert_eq!(all[3], "last");

        assert!(read_tail_lines(&path, 0).unwrap().is_empty());
    }

    #[test]
    fn read_tail_lines_handles_utf16le_bom() {
        let dir = TestDir::new("tail-utf16");
        let path = dir.0.join("utf16.log");
        let text = "line1\r\nline2\nline3\n";
        let mut bytes = vec![0xFFu8, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&path, bytes).unwrap();

        assert_eq!(read_tail_lines(&path, 2).unwrap(), vec!["line2", "line3"]);
    }

    #[test]
    fn jsonl_lossy_reports_corrupt_line_numbers() {
        let dir = TestDir::new("jsonl-lossy");
        let path = dir.0.join("items.jsonl");
        fs::write(&path, "\u{FEFF}1\n\nbad\n3\n").unwrap();

        assert!(read_jsonl::<i32>(&path).is_err());
        let report = read_jsonl_lossy::<i32>(&path).unwrap();
        assert_eq!(report.items, vec![1, 3]);
        assert_eq!(report.skipped_corrupt_lines, 1);
        assert_eq!(report.corrupt_line_numbers, vec![3]);
    }
}
