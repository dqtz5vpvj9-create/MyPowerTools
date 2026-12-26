use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};

use crate::error::{Result, UpdaterError};
use crate::hash::is_public_key_hex;

/// Embedded production Ed25519 public key (64 hex chars, 32 raw bytes).
/// Matches `ota-history/ota-signing-public-key.txt`, `scripts/ota-update.ps1`,
/// and `MacInstallLogic.EmbeddedPublicKeyHex`.
pub const EMBEDDED_PUBLIC_KEY_HEX: &str =
    "0288efe271c9788b64eca7788fb074da696a08c890fb534ddef549a8648a1b4a";

/// Drops a leading UTF-8 BOM (`0xEF 0xBB 0xBF`) if present, matching how legacy
/// PowerShell `ReadAllText` and `MacInstallLogic.StripUtf8Bom` read feeds.
pub fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// Parses a trusted 64-character hexadecimal Ed25519 public key into a
/// validated `ed25519_dalek::VerifyingKey`.
pub fn parse_public_key_hex(public_key_hex: &str) -> Result<VerifyingKey> {
    let trimmed = public_key_hex.trim();
    if !is_public_key_hex(trimmed) {
        return Err(UpdaterError::InvalidSignature(
            "trusted Ed25519 public key must be 64 hexadecimal characters".to_owned(),
        ));
    }
    let bytes = hex::decode(trimmed)
        .map_err(|err| UpdaterError::InvalidSignature(format!("invalid public key hex: {err}")))?;
    let array: [u8; 32] = bytes.try_into().map_err(|_| {
        UpdaterError::InvalidSignature("Ed25519 public key must decode to 32 bytes".to_owned())
    })?;
    VerifyingKey::from_bytes(&array).map_err(|err| {
        UpdaterError::InvalidSignature(format!("invalid Ed25519 public key point: {err}"))
    })
}

/// Decodes a detached Base64-encoded 64-byte Ed25519 signature.
pub fn parse_signature_base64(signature_b64: &str) -> Result<Signature> {
    let trimmed = signature_b64.trim();
    if trimmed.is_empty() {
        return Err(UpdaterError::InvalidSignature(
            "signed feed is missing its detached Ed25519 signature (.sig)".to_owned(),
        ));
    }
    let decoded = BASE64_STANDARD.decode(trimmed).map_err(|err| {
        UpdaterError::InvalidSignature(format!("signature is not valid Base64: {err}"))
    })?;
    let array: [u8; 64] = decoded.try_into().map_err(|_| {
        UpdaterError::InvalidSignature("Ed25519 signature must decode to 64 bytes".to_owned())
    })?;
    Ok(Signature::from_bytes(&array))
}

/// Resolves the trusted public key hex using legacy precedence:
/// explicit hex > explicit file > `<state_root>/ota-signing-public-key.txt` > embedded key.
/// Never trusts the `signing.publicKeyHex` field embedded inside an untrusted feed.
pub fn resolve_public_key(
    explicit_hex: Option<&str>,
    explicit_path: Option<&Path>,
    state_root: Option<&Path>,
) -> Result<String> {
    if let Some(hex_key) = explicit_hex.map(str::trim).filter(|s| !s.is_empty()) {
        if !is_public_key_hex(hex_key) {
            return Err(UpdaterError::InvalidSignature(
                "explicit --public-key-hex must be 64 hexadecimal characters".to_owned(),
            ));
        }
        return Ok(hex_key.to_ascii_lowercase());
    }

    if let Some(path) = explicit_path {
        let content = std::fs::read_to_string(path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                UpdaterError::NotFound(path.to_path_buf())
            } else {
                UpdaterError::Io(err)
            }
        })?;
        let trimmed = content.trim().trim_start_matches('\u{FEFF}');
        if !is_public_key_hex(trimmed) {
            return Err(UpdaterError::InvalidSignature(format!(
                "public key file '{}' does not contain a 64-character hex Ed25519 key",
                path.display()
            )));
        }
        return Ok(trimmed.to_ascii_lowercase());
    }

    if let Some(state) = state_root {
        let key_path = state.join("ota-signing-public-key.txt");
        if key_path.is_file()
            && let Ok(content) = std::fs::read_to_string(&key_path)
        {
            let trimmed = content.trim().trim_start_matches('\u{FEFF}');
            if is_public_key_hex(trimmed) {
                return Ok(trimmed.to_ascii_lowercase());
            }
        }
    }

    Ok(EMBEDDED_PUBLIC_KEY_HEX.to_owned())
}

/// Verifies a feed payload's detached Ed25519 signature using `ed25519-dalek`
/// `verify_strict` (rejecting malleable signatures and small-order points).
///
/// The signed message covers the UTF-8 feed bytes with any leading UTF-8 BOM
/// removed, matching `scripts/ota-update.ps1` and `MacInstallLogic.VerifyFeedSignature`.
pub fn verify_feed_signature(
    feed_bytes: &[u8],
    signature_b64: Option<&str>,
    trusted_public_key_hex: &str,
    feed_signed: bool,
    allow_unsigned: bool,
) -> Result<()> {
    if !feed_signed {
        if allow_unsigned {
            return Ok(());
        }
        return Err(UpdaterError::UnsignedFeedRejected(
            "OTA feed is unsigned; pass --allow-unsigned only for local/development validation"
                .to_owned(),
        ));
    }

    let verifying_key = parse_public_key_hex(trusted_public_key_hex)?;
    let signature_text = signature_b64.ok_or_else(|| {
        UpdaterError::InvalidSignature(
            "signed OTA feed is missing its detached signature (.sig)".to_owned(),
        )
    })?;
    let signature = parse_signature_base64(signature_text)?;
    let message = strip_utf8_bom(feed_bytes);
    if std::str::from_utf8(message).is_err() {
        return Err(UpdaterError::InvalidSignature(
            "OTA feed bytes are not valid UTF-8".to_owned(),
        ));
    }

    verifying_key
        .verify_strict(message, &signature)
        .map_err(|err| {
            UpdaterError::InvalidSignature(format!(
                "Ed25519 signature does not match the feed bytes: {err}"
            ))
        })
}
