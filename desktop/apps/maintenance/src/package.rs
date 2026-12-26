//! Pure Rust verification for signed `MPTMNT01` maintenance update packages.
//!
//! Wire format:
//! - Bytes `0..8`: exact ASCII magic `MPTMNT01`.
//! - Bytes `8..16`: little-endian `u64` monotonic release sequence (`> installed_sequence`).
//! - Bytes `16..20`: little-endian `u32` payload byte length.
//! - Bytes `20..52`: SHA-256 digest of the payload image.
//! - Bytes `52..116`: raw Ed25519 signature over exact bytes `0..52`.
//! - Bytes `116..116 + payload_len`: single valid win-x64 PE32+ `mpt-maintenance.exe` image.
//!
//! This module performs no file I/O, no OS actions, and uses no `unsafe` code.

use anyhow::{Result, anyhow, bail};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

/// Maximum accepted total size (header plus payload image) of a maintenance package.
pub const MAX_PACKAGE_BYTES: usize = 32 * 1024 * 1024;

const MAGIC: &[u8; 8] = b"MPTMNT01";
const MAGIC_LEN: usize = 8;
const SEQUENCE_LEN: usize = 8;
const PAYLOAD_LEN_FIELD_LEN: usize = 4;
const SHA256_LEN: usize = 32;
const SIGNED_PREFIX_LEN: usize = MAGIC_LEN + SEQUENCE_LEN + PAYLOAD_LEN_FIELD_LEN + SHA256_LEN;
const SIGNATURE_LEN: usize = 64;
const HEADER_LEN: usize = SIGNED_PREFIX_LEN + SIGNATURE_LEN;

const _: () = assert!(SIGNED_PREFIX_LEN == 52);
const _: () = assert!(HEADER_LEN == 116);

/// Immutable production Ed25519 verifying key (matches `apps/updater`).
const PRODUCTION_PUBLIC_KEY_HEX: &str =
    "0288efe271c9788b64eca7788fb074da696a08c890fb534ddef549a8648a1b4a";

const DOS_HEADER_LEN: usize = 0x40;
const DOS_LFANEW_OFFSET: usize = 0x3C;
const PE_SIGNATURE: &[u8; 4] = b"PE\0\0";
const COFF_HEADER_LEN: usize = 20;
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_FILE_EXECUTABLE_IMAGE: u16 = 0x0002;
const IMAGE_FILE_DLL: u16 = 0x2000;
const PE32_PLUS_FIXED_OPTIONAL_HEADER_LEN: usize = 0x70;
const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x020B;
const OPTIONAL_HEADER_SUBSYSTEM_OFFSET: usize = 0x44;
const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
const IMAGE_SUBSYSTEM_WINDOWS_CUI: u16 = 3;
const SECTION_HEADER_LEN: usize = 40;

/// Verified maintenance package borrowing its payload image directly from the input buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedPackage<'a> {
    pub sequence: u64,
    pub image: &'a [u8],
    pub sha256: [u8; 32],
}

/// Strictly verifies a signed `MPTMNT01` maintenance package against the immutable production
/// Ed25519 public key and rejects replay, rollback, truncation, trailing bytes, size overflow,
/// tampering, and invalid non-PE32+/AMD64 images.
pub fn verify(input: &[u8], installed_sequence: u64) -> Result<VerifiedPackage<'_>> {
    let public_key = production_public_key_bytes()?;
    verify_with_key(input, installed_sequence, &public_key)
}

fn production_public_key_bytes() -> Result<[u8; 32]> {
    let decoded = hex::decode(PRODUCTION_PUBLIC_KEY_HEX)
        .map_err(|_| anyhow!("embedded maintenance public key hex is invalid"))?;
    decoded
        .try_into()
        .map_err(|_| anyhow!("embedded maintenance public key must be 32 bytes"))
}

fn verify_with_key<'a>(
    input: &'a [u8],
    installed_sequence: u64,
    public_key_bytes: &[u8; 32],
) -> Result<VerifiedPackage<'a>> {
    if input.len() > MAX_PACKAGE_BYTES {
        bail!(
            "maintenance package exceeds maximum size ({} > {MAX_PACKAGE_BYTES} bytes)",
            input.len()
        );
    }
    if input.len() < HEADER_LEN {
        bail!(
            "maintenance package is truncated ({} < {HEADER_LEN} bytes)",
            input.len()
        );
    }

    let signed_prefix = &input[..SIGNED_PREFIX_LEN];
    if signed_prefix.get(..MAGIC_LEN) != Some(MAGIC.as_slice()) {
        bail!("maintenance package magic header does not match MPTMNT01");
    }

    let seq_start = MAGIC_LEN;
    let seq_end = seq_start + SEQUENCE_LEN;
    let len_start = seq_end;
    let len_end = len_start + PAYLOAD_LEN_FIELD_LEN;
    let digest_start = len_end;
    let digest_end = digest_start + SHA256_LEN;

    let sequence_bytes: [u8; 8] = signed_prefix[seq_start..seq_end]
        .try_into()
        .map_err(|_| anyhow!("invalid release sequence field width"))?;
    let payload_len_bytes: [u8; 4] = signed_prefix[len_start..len_end]
        .try_into()
        .map_err(|_| anyhow!("invalid payload length field width"))?;
    let expected_sha256: [u8; 32] = signed_prefix[digest_start..digest_end]
        .try_into()
        .map_err(|_| anyhow!("invalid SHA-256 field width"))?;
    let signature_bytes: [u8; 64] = input[SIGNED_PREFIX_LEN..HEADER_LEN]
        .try_into()
        .map_err(|_| anyhow!("invalid Ed25519 signature field width"))?;

    let sequence = u64::from_le_bytes(sequence_bytes);
    if sequence <= installed_sequence {
        bail!(
            "maintenance package sequence {sequence} is not newer than installed sequence \
             {installed_sequence}"
        );
    }

    let payload_len = usize::try_from(u32::from_le_bytes(payload_len_bytes))
        .map_err(|_| anyhow!("maintenance package payload length overflows platform usize"))?;
    if payload_len == 0 {
        bail!("maintenance package payload is empty");
    }

    let expected_total = HEADER_LEN
        .checked_add(payload_len)
        .ok_or_else(|| anyhow!("maintenance package total length overflows usize"))?;
    if expected_total > MAX_PACKAGE_BYTES {
        bail!(
            "declared maintenance package size exceeds maximum ({expected_total} > \
             {MAX_PACKAGE_BYTES} bytes)"
        );
    }
    if input.len() != expected_total {
        bail!(
            "maintenance package length mismatch: expected {expected_total} bytes, got {} bytes",
            input.len()
        );
    }

    let verifying_key = VerifyingKey::from_bytes(public_key_bytes)
        .map_err(|_| anyhow!("invalid Ed25519 verifying key"))?;
    let signature = Signature::from_bytes(&signature_bytes);
    verifying_key
        .verify_strict(signed_prefix, &signature)
        .map_err(|_| anyhow!("maintenance package Ed25519 signature verification failed"))?;

    let image = &input[HEADER_LEN..expected_total];
    let actual_sha256 = sha256_digest(image);
    if !fixed_bytes_eq(&actual_sha256, &expected_sha256) {
        bail!("maintenance package payload SHA-256 does not match signed digest");
    }

    validate_win_x64_pe32_plus(image)?;

    Ok(VerifiedPackage {
        sequence,
        image,
        sha256: actual_sha256,
    })
}

fn sha256_digest(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn fixed_bytes_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut diff: u8 = 0;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn validate_win_x64_pe32_plus(image: &[u8]) -> Result<()> {
    if image.len() < DOS_HEADER_LEN || image.get(..2) != Some(b"MZ".as_slice()) {
        bail!("maintenance image is missing a valid MZ DOS header");
    }

    let e_lfanew = read_u32_le(image, DOS_LFANEW_OFFSET, "e_lfanew")?;
    let pe_offset =
        usize::try_from(e_lfanew).map_err(|_| anyhow!("PE header offset overflows usize"))?;
    if pe_offset < DOS_HEADER_LEN {
        bail!("maintenance image PE header overlaps the DOS header");
    }

    let pe_sig_end = pe_offset
        .checked_add(PE_SIGNATURE.len())
        .ok_or_else(|| anyhow!("PE signature offset overflows usize"))?;
    if image.get(pe_offset..pe_sig_end) != Some(PE_SIGNATURE.as_slice()) {
        bail!("maintenance image is missing the PE signature");
    }

    let coff_offset = pe_sig_end;
    let opt_offset = coff_offset
        .checked_add(COFF_HEADER_LEN)
        .ok_or_else(|| anyhow!("COFF header offset overflows usize"))?;
    if opt_offset > image.len() {
        bail!("maintenance image is truncated inside the COFF header");
    }

    let machine = read_u16_le(image, coff_offset, "COFF Machine")?;
    if machine != IMAGE_FILE_MACHINE_AMD64 {
        bail!("maintenance image is not AMD64 (found machine 0x{machine:04x})");
    }

    let number_of_sections = read_u16_le(image, coff_offset + 2, "COFF NumberOfSections")?;
    if number_of_sections == 0 {
        bail!("maintenance image has no PE sections");
    }

    let size_of_optional_header = usize::from(read_u16_le(
        image,
        coff_offset + 16,
        "COFF SizeOfOptionalHeader",
    )?);
    if size_of_optional_header < PE32_PLUS_FIXED_OPTIONAL_HEADER_LEN {
        bail!("maintenance image optional header is too small for PE32+");
    }

    let characteristics = read_u16_le(image, coff_offset + 18, "COFF Characteristics")?;
    if (characteristics & IMAGE_FILE_EXECUTABLE_IMAGE) == 0 {
        bail!("maintenance image is not marked as an executable image");
    }
    if (characteristics & IMAGE_FILE_DLL) != 0 {
        bail!("maintenance image must be an executable, not a DLL");
    }

    let sections_offset = opt_offset
        .checked_add(size_of_optional_header)
        .ok_or_else(|| anyhow!("PE optional header end offset overflows usize"))?;
    if sections_offset > image.len() {
        bail!("maintenance image is truncated inside the PE32+ optional header");
    }

    let opt_magic = read_u16_le(image, opt_offset, "OptionalHeader Magic")?;
    if opt_magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC {
        bail!("maintenance image is not PE32+ (found magic 0x{opt_magic:04x})");
    }

    let subsystem_offset = opt_offset
        .checked_add(OPTIONAL_HEADER_SUBSYSTEM_OFFSET)
        .ok_or_else(|| anyhow!("PE subsystem offset overflows usize"))?;
    let subsystem = read_u16_le(image, subsystem_offset, "OptionalHeader Subsystem")?;
    if subsystem != IMAGE_SUBSYSTEM_WINDOWS_GUI && subsystem != IMAGE_SUBSYSTEM_WINDOWS_CUI {
        bail!("maintenance image has unsupported Windows subsystem {subsystem}");
    }

    let section_table_len = usize::from(number_of_sections)
        .checked_mul(SECTION_HEADER_LEN)
        .ok_or_else(|| anyhow!("PE section table size overflows usize"))?;
    let section_table_end = sections_offset
        .checked_add(section_table_len)
        .ok_or_else(|| anyhow!("PE section table end offset overflows usize"))?;
    if section_table_end > image.len() {
        bail!("maintenance image is truncated inside the PE section table");
    }

    Ok(())
}

fn read_u16_le(bytes: &[u8], offset: usize, label: &str) -> Result<u16> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| anyhow!("{label} offset overflows usize"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| anyhow!("PE image truncated while reading {label}"))?;
    let raw: [u8; 2] = slice
        .try_into()
        .map_err(|_| anyhow!("invalid {label} width"))?;
    Ok(u16::from_le_bytes(raw))
}

fn read_u32_le(bytes: &[u8], offset: usize, label: &str) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| anyhow!("{label} offset overflows usize"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| anyhow!("PE image truncated while reading {label}"))?;
    let raw: [u8; 4] = slice
        .try_into()
        .map_err(|_| anyhow!("invalid {label} width"))?;
    Ok(u32::from_le_bytes(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn test_signing_key(seed_byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed_byte; 32])
    }

    fn minimal_pe32_plus(subsystem: u16) -> Vec<u8> {
        let pe_offset: usize = 0x80;
        let coff_offset = pe_offset + PE_SIGNATURE.len();
        let opt_offset = coff_offset + COFF_HEADER_LEN;
        let opt_size: usize = 0xF0;
        let section_offset = opt_offset + opt_size;
        let section_end = section_offset + SECTION_HEADER_LEN;
        let total_len: usize = 0x200;

        let mut pe = vec![0u8; total_len];
        pe[0..2].copy_from_slice(b"MZ");
        pe[DOS_LFANEW_OFFSET..DOS_LFANEW_OFFSET + 4]
            .copy_from_slice(&(pe_offset as u32).to_le_bytes());

        pe[pe_offset..pe_offset + 4].copy_from_slice(PE_SIGNATURE);

        pe[coff_offset..coff_offset + 2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        pe[coff_offset + 2..coff_offset + 4].copy_from_slice(&1u16.to_le_bytes());
        pe[coff_offset + 16..coff_offset + 18].copy_from_slice(&(opt_size as u16).to_le_bytes());
        pe[coff_offset + 18..coff_offset + 20]
            .copy_from_slice(&IMAGE_FILE_EXECUTABLE_IMAGE.to_le_bytes());

        pe[opt_offset..opt_offset + 2]
            .copy_from_slice(&IMAGE_NT_OPTIONAL_HDR64_MAGIC.to_le_bytes());
        pe[opt_offset + 56..opt_offset + 60].copy_from_slice(&0x2000u32.to_le_bytes());
        pe[opt_offset + 60..opt_offset + 64].copy_from_slice(&(total_len as u32).to_le_bytes());
        pe[opt_offset + OPTIONAL_HEADER_SUBSYSTEM_OFFSET
            ..opt_offset + OPTIONAL_HEADER_SUBSYSTEM_OFFSET + 2]
            .copy_from_slice(&subsystem.to_le_bytes());
        pe[opt_offset + 108..opt_offset + 112].copy_from_slice(&16u32.to_le_bytes());

        pe[section_offset..section_offset + 5].copy_from_slice(b".text");
        debug_assert_eq!(section_end, 0x1B0);
        pe
    }

    fn build_signed_package_raw(
        signing_key: &SigningKey,
        sequence: u64,
        declared_len: u32,
        digest: [u8; 32],
        image: &[u8],
    ) -> Vec<u8> {
        let mut prefix = [0u8; SIGNED_PREFIX_LEN];
        prefix[0..8].copy_from_slice(MAGIC);
        prefix[8..16].copy_from_slice(&sequence.to_le_bytes());
        prefix[16..20].copy_from_slice(&declared_len.to_le_bytes());
        prefix[20..52].copy_from_slice(&digest);
        let signature = signing_key.sign(&prefix);

        let mut out = Vec::with_capacity(HEADER_LEN + image.len());
        out.extend_from_slice(&prefix);
        out.extend_from_slice(&signature.to_bytes());
        out.extend_from_slice(image);
        out
    }

    fn build_signed_package(signing_key: &SigningKey, sequence: u64, image: &[u8]) -> Vec<u8> {
        let declared_len = u32::try_from(image.len()).expect("test image fits in u32");
        let digest = sha256_digest(image);
        build_signed_package_raw(signing_key, sequence, declared_len, digest, image)
    }

    #[test]
    fn signed_maintenance_rejects_tamper_and_replay() {
        let signing_key = test_signing_key(0x42);
        let public_key = signing_key.verifying_key().to_bytes();
        let other_public_key = test_signing_key(0x5B).verifying_key().to_bytes();
        let image = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        let expected_sha256 = sha256_digest(&image);
        let package = build_signed_package(&signing_key, 2, &image);

        let verified = verify_with_key(&package, 0, &public_key).expect("valid signed package");
        assert_eq!(verified.sequence, 2);
        assert_eq!(verified.image, image.as_slice());
        assert_eq!(verified.sha256, expected_sha256);
        assert_eq!(verified.image.as_ptr(), package[HEADER_LEN..].as_ptr());

        // Reject replay (equal) and rollback (older).
        assert!(verify_with_key(&package, 2, &public_key).is_err());
        assert!(verify_with_key(&package, 3, &public_key).is_err());

        // Reject single-bit tampering across magic, sequence, length, digest, signature, and image.
        for offset in [0, 8, 16, 20, 52, 115, HEADER_LEN, HEADER_LEN + 200] {
            let mut tampered = package.clone();
            tampered[offset] ^= 0x01;
            assert!(
                verify_with_key(&tampered, 0, &public_key).is_err(),
                "tamper at offset {offset} must be rejected"
            );
        }

        // Reject trailing byte and truncated image.
        let mut with_trailing = package.clone();
        with_trailing.push(0x00);
        assert!(verify_with_key(&with_trailing, 0, &public_key).is_err());

        let mut truncated = package.clone();
        truncated.pop();
        assert!(verify_with_key(&truncated, 0, &public_key).is_err());

        // Reject alternative key and reject test-signed package under immutable production key.
        assert!(verify_with_key(&package, 0, &other_public_key).is_err());
        assert!(verify(&package, 0).is_err());
    }

    #[test]
    fn production_public_key_is_valid_ed25519_key() {
        let key_bytes = production_public_key_bytes().expect("valid production key bytes");
        assert_eq!(hex::encode(key_bytes), PRODUCTION_PUBLIC_KEY_HEX);
        VerifyingKey::from_bytes(&key_bytes).expect("valid Ed25519 verifying key");
    }

    #[test]
    fn rejects_boundary_and_overflow_sizes() {
        let signing_key = test_signing_key(0x17);
        let public_key = signing_key.verifying_key().to_bytes();
        let image = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_GUI);
        let digest = sha256_digest(&image);

        assert!(verify_with_key(&[], 0, &public_key).is_err());
        assert!(verify_with_key(&vec![0u8; HEADER_LEN - 1], 0, &public_key).is_err());

        // Reject empty payload even when signed.
        let empty_payload = build_signed_package(&signing_key, 1, &[]);
        assert!(verify_with_key(&empty_payload, 0, &public_key).is_err());

        // Reject declared lengths that overflow or exceed MAX_PACKAGE_BYTES.
        let max_u32_len = build_signed_package_raw(&signing_key, 1, u32::MAX, digest, &[]);
        assert!(verify_with_key(&max_u32_len, 0, &public_key).is_err());

        let over_max_declared =
            u32::try_from(MAX_PACKAGE_BYTES - HEADER_LEN + 1).expect("fits in u32");
        let over_max_header =
            build_signed_package_raw(&signing_key, 1, over_max_declared, digest, &[]);
        assert!(verify_with_key(&over_max_header, 0, &public_key).is_err());

        let oversized_input = vec![0u8; MAX_PACKAGE_BYTES + 1];
        assert!(verify_with_key(&oversized_input, 0, &public_key).is_err());

        // Reject signed length mismatches (both trailing byte and truncation).
        let image_len = u32::try_from(image.len()).expect("test image fits in u32");
        let signed_trailing =
            build_signed_package_raw(&signing_key, 1, image_len - 1, digest, &image);
        assert!(verify_with_key(&signed_trailing, 0, &public_key).is_err());

        let signed_truncated =
            build_signed_package_raw(&signing_key, 1, image_len + 1, digest, &image);
        assert!(verify_with_key(&signed_truncated, 0, &public_key).is_err());

        // Sequence boundary at u64::MAX must accept u64::MAX - 1 and reject replay at u64::MAX.
        let max_seq_pkg = build_signed_package(&signing_key, u64::MAX, &image);
        let ok = verify_with_key(&max_seq_pkg, u64::MAX - 1, &public_key)
            .expect("u64::MAX sequence is newer than u64::MAX - 1");
        assert_eq!(ok.sequence, u64::MAX);
        assert!(verify_with_key(&max_seq_pkg, u64::MAX, &public_key).is_err());
    }

    #[test]
    fn rejects_mismatched_signed_digest_and_weak_key() {
        let signing_key = test_signing_key(0x23);
        let public_key = signing_key.verifying_key().to_bytes();
        let image = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        let mut wrong_digest = sha256_digest(&image);
        wrong_digest[0] ^= 0xFF;

        let image_len = u32::try_from(image.len()).expect("test image fits in u32");
        let mismatched = build_signed_package_raw(&signing_key, 1, image_len, wrong_digest, &image);
        assert!(verify_with_key(&mismatched, 0, &public_key).is_err());

        // Reject small-order identity public key with all-zero signature.
        let mut identity_key = [0u8; 32];
        identity_key[0] = 1;
        let mut forged = build_signed_package(&signing_key, 1, &image);
        forged[SIGNED_PREFIX_LEN..HEADER_LEN].fill(0);
        assert!(verify_with_key(&forged, 0, &identity_key).is_err());
    }

    #[test]
    fn rejects_invalid_pe_images_and_accepts_gui_and_cui_win_x64() {
        let signing_key = test_signing_key(0x31);
        let public_key = signing_key.verifying_key().to_bytes();

        for subsystem in [IMAGE_SUBSYSTEM_WINDOWS_GUI, IMAGE_SUBSYSTEM_WINDOWS_CUI] {
            let valid = minimal_pe32_plus(subsystem);
            let pkg = build_signed_package(&signing_key, 1, &valid);
            let verified =
                verify_with_key(&pkg, 0, &public_key).expect("valid win-x64 PE32+ image");
            assert_eq!(verified.image, valid.as_slice());
        }

        // Signed payload containing an extra PE overlay (e.g. Authenticode table) is accepted.
        let mut with_overlay = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        with_overlay.extend_from_slice(&[0xAA; 64]);
        let overlay_pkg = build_signed_package(&signing_key, 1, &with_overlay);
        assert!(verify_with_key(&overlay_pkg, 0, &public_key).is_ok());

        let mut bad_cases: Vec<(&str, Vec<u8>)> = Vec::new();

        let mut elf = vec![0u8; 512];
        elf[..4].copy_from_slice(b"\x7fELF");
        bad_cases.push(("non-mz", elf));

        let mut short_mz = vec![0u8; DOS_HEADER_LEN - 1];
        short_mz[..2].copy_from_slice(b"MZ");
        bad_cases.push(("short-dos-header", short_mz));

        let mut overlapping_lfanew = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        overlapping_lfanew[DOS_LFANEW_OFFSET..DOS_LFANEW_OFFSET + 4]
            .copy_from_slice(&0x10u32.to_le_bytes());
        bad_cases.push(("overlapping-lfanew", overlapping_lfanew));

        let mut oob_lfanew = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        oob_lfanew[DOS_LFANEW_OFFSET..DOS_LFANEW_OFFSET + 4]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        bad_cases.push(("oob-lfanew", oob_lfanew));

        let mut bad_pe_sig = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        bad_pe_sig[0x80..0x84].copy_from_slice(b"PE\0\x01");
        bad_cases.push(("bad-pe-sig", bad_pe_sig));

        let mut x86_machine = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        x86_machine[0x84..0x86].copy_from_slice(&0x014Cu16.to_le_bytes());
        bad_cases.push(("x86-machine", x86_machine));

        let mut arm64_machine = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        arm64_machine[0x84..0x86].copy_from_slice(&0xAA64u16.to_le_bytes());
        bad_cases.push(("arm64-machine", arm64_machine));

        let mut zero_sections = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        zero_sections[0x86..0x88].copy_from_slice(&0u16.to_le_bytes());
        bad_cases.push(("zero-sections", zero_sections));

        let mut dll_image = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        let dll_chars = IMAGE_FILE_EXECUTABLE_IMAGE | IMAGE_FILE_DLL;
        dll_image[0x96..0x98].copy_from_slice(&dll_chars.to_le_bytes());
        bad_cases.push(("dll-flag", dll_image));

        let mut non_executable = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        non_executable[0x96..0x98].copy_from_slice(&0u16.to_le_bytes());
        bad_cases.push(("missing-executable-flag", non_executable));

        let mut zero_opt_size = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        zero_opt_size[0x94..0x96].copy_from_slice(&0u16.to_le_bytes());
        bad_cases.push(("zero-opt-size", zero_opt_size));

        let mut tiny_opt_size = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        tiny_opt_size[0x94..0x96].copy_from_slice(&64u16.to_le_bytes());
        bad_cases.push(("tiny-opt-size", tiny_opt_size));

        let mut oob_opt_size = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        oob_opt_size[0x94..0x96].copy_from_slice(&0x0400u16.to_le_bytes());
        bad_cases.push(("oob-opt-size", oob_opt_size));

        let mut pe32_magic = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        pe32_magic[0x98..0x9A].copy_from_slice(&0x010Bu16.to_le_bytes());
        bad_cases.push(("pe32-magic", pe32_magic));

        let mut native_subsystem = minimal_pe32_plus(1);
        native_subsystem
            [0x98 + OPTIONAL_HEADER_SUBSYSTEM_OFFSET..0x98 + OPTIONAL_HEADER_SUBSYSTEM_OFFSET + 2]
            .copy_from_slice(&1u16.to_le_bytes());
        bad_cases.push(("native-subsystem", native_subsystem));

        let mut truncated_sections = minimal_pe32_plus(IMAGE_SUBSYSTEM_WINDOWS_CUI);
        truncated_sections[0x86..0x88].copy_from_slice(&10u16.to_le_bytes());
        bad_cases.push(("truncated-section-table", truncated_sections));

        for (label, bad_image) in bad_cases {
            let pkg = build_signed_package(&signing_key, 1, &bad_image);
            assert!(
                verify_with_key(&pkg, 0, &public_key).is_err(),
                "invalid PE image case '{label}' must be rejected"
            );
        }
    }
}
