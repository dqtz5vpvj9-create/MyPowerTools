use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::{Result, UpdaterError};

const IO_BUF_SIZE: usize = 64 * 1024;

/// Returns `true` when `value` is exactly 64 ASCII hexadecimal digits.
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns `true` when `value` is exactly 64 ASCII hex digits (raw 32-byte Ed25519 key).
pub fn is_public_key_hex(value: &str) -> bool {
    is_sha256_hex(value)
}

/// Computes the lowercase hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Streams `path` and returns `(byte_length, lowercase_sha256_hex)`.
pub fn sha256_file(path: &Path) -> Result<(u64, String)> {
    let file = File::open(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            UpdaterError::NotFound(path.to_path_buf())
        } else {
            UpdaterError::Io(err)
        }
    })?;
    let mut reader = BufReader::with_capacity(IO_BUF_SIZE, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; IO_BUF_SIZE];
    let mut total: u64 = 0;

    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total = total.saturating_add(read as u64);
    }

    Ok((total, hex::encode(hasher.finalize())))
}

/// Constant-time comparison of two lowercase/case-insensitive hex strings of equal length.
pub fn constant_time_eq_ascii_ignore_case(left: &str, right: &str) -> bool {
    let lb = left.as_bytes();
    let rb = right.as_bytes();
    if lb.len() != rb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in lb.iter().zip(rb.iter()) {
        diff |= a.to_ascii_lowercase() ^ b.to_ascii_lowercase();
    }
    diff == 0
}

/// Verifies that `path` is a regular non-symlink file matching `expected_sha256` and
/// optional `expected_len`.
pub fn verify_file_integrity(
    path: &Path,
    expected_sha256: &str,
    expected_len: Option<u64>,
) -> Result<u64> {
    if !is_sha256_hex(expected_sha256) {
        return Err(UpdaterError::IntegrityMismatch {
            path: path.display().to_string(),
            detail: format!("invalid expected SHA-256 '{expected_sha256}'"),
        });
    }

    let meta = std::fs::symlink_metadata(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            UpdaterError::NotFound(path.to_path_buf())
        } else {
            UpdaterError::Io(err)
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to hash symlink '{}'",
            path.display()
        )));
    }
    if !meta.file_type().is_file() {
        return Err(UpdaterError::IntegrityMismatch {
            path: path.display().to_string(),
            detail: "target is not a regular file".to_owned(),
        });
    }

    let (actual_len, actual_hash) = sha256_file(path)?;
    if let Some(len) = expected_len
        && actual_len != len
    {
        return Err(UpdaterError::IntegrityMismatch {
            path: path.display().to_string(),
            detail: format!("size mismatch: expected {len} bytes, got {actual_len} bytes"),
        });
    }

    if !constant_time_eq_ascii_ignore_case(&actual_hash, expected_sha256) {
        return Err(UpdaterError::IntegrityMismatch {
            path: path.display().to_string(),
            detail: format!(
                "sha256 mismatch: expected {}, got {actual_hash}",
                expected_sha256.to_ascii_lowercase()
            ),
        });
    }

    Ok(actual_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_bytes_and_validates_hex() {
        let digest = sha256_bytes(b"hello");
        assert_eq!(
            digest,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert!(is_sha256_hex(&digest));
        assert!(is_sha256_hex(&digest.to_ascii_uppercase()));
        assert!(!is_sha256_hex("abc"));
        assert!(!is_sha256_hex(&"z".repeat(64)));
        assert!(constant_time_eq_ascii_ignore_case(
            &digest,
            &digest.to_ascii_uppercase()
        ));
        assert!(!constant_time_eq_ascii_ignore_case(&digest, &"0".repeat(64)));
    }

    #[test]
    fn verifies_file_integrity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("sample.bin");
        std::fs::write(&file, b"mypowertools").expect("write");
        let expected = sha256_bytes(b"mypowertools");

        assert_eq!(
            verify_file_integrity(&file, &expected, Some(12)).expect("valid"),
            12
        );
        assert!(verify_file_integrity(&file, &expected, Some(99)).is_err());
        assert!(verify_file_integrity(&file, &"0".repeat(64), Some(12)).is_err());
    }
}
