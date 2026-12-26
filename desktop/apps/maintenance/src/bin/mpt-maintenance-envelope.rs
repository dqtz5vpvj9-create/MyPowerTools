//! Offline packaging CLI for MyPowerTools maintenance envelopes.
//!
//! Prepares unsigned 52-byte headers for external signing or combines a publicly
//! supplied detached 64-byte Ed25519 signature with an image into a verified
//! package. This binary never loads, generates, or processes private keys and
//! never signs data.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 8] = b"MPTMNT01";
const HEADER_LEN: usize = 52;
const SIGNATURE_LEN: usize = 64;
const ENVELOPE_OVERHEAD: usize = HEADER_LEN + SIGNATURE_LEN;

const USAGE_PREPARE: &str = "mpt-maintenance-envelope prepare <image> <sequence> <new-header>";
const USAGE_ASSEMBLE: &str =
    "mpt-maintenance-envelope assemble <image> <sequence> <signature-file> <new-package>";

const _: () = assert!(mpt_maintenance::package::MAX_PACKAGE_BYTES >= ENVELOPE_OVERHEAD);

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

fn main() -> Result<()> {
    let args: Vec<OsString> = std::env::args_os().collect();
    run_cli(&args)
}

fn run_cli(args: &[OsString]) -> Result<()> {
    match args.get(1..).unwrap_or(&[]) {
        [cmd, image, sequence, header_out] if cmd.to_str() == Some("prepare") => {
            cmd_prepare(Path::new(image), sequence, Path::new(header_out))
        }
        [cmd, image, sequence, signature_file, package_out] if cmd.to_str() == Some("assemble") => {
            cmd_assemble(
                Path::new(image),
                sequence,
                Path::new(signature_file),
                Path::new(package_out),
            )
        }
        _ => bail!("usage:\n  {USAGE_PREPARE}\n  {USAGE_ASSEMBLE}"),
    }
}

fn cmd_prepare(image_path: &Path, sequence_arg: &OsStr, header_out: &Path) -> Result<()> {
    let sequence = parse_sequence(sequence_arg)?;
    ensure_output_absent(header_out)?;
    let max_image = max_image_bytes()?;
    let image = read_bounded_regular_file(image_path, max_image, "image file")?;
    let header = build_header(&image, sequence)?;
    write_new_file(header_out, &header)
}

fn cmd_assemble(
    image_path: &Path,
    sequence_arg: &OsStr,
    signature_path: &Path,
    package_out: &Path,
) -> Result<()> {
    let sequence = parse_sequence(sequence_arg)?;
    ensure_output_absent(package_out)?;
    let max_image = max_image_bytes()?;
    let image = read_bounded_regular_file(image_path, max_image, "image file")?;
    let signature = read_bounded_regular_file(signature_path, SIGNATURE_LEN, "signature file")?;
    let package = assemble_package(&image, sequence, &signature)?;
    write_new_file(package_out, &package)
}

fn parse_sequence(raw: &OsStr) -> Result<u64> {
    let text = raw
        .to_str()
        .context("sequence must be valid ASCII decimal digits")?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        bail!("sequence must be a positive base-10 integer, got '{text}'");
    }
    let sequence = text
        .parse::<u64>()
        .with_context(|| format!("sequence '{text}' does not fit in u64"))?;
    if sequence == 0 {
        bail!("sequence must be positive (greater than 0)");
    }
    Ok(sequence)
}

fn max_image_bytes() -> Result<usize> {
    let budget = mpt_maintenance::package::MAX_PACKAGE_BYTES
        .checked_sub(ENVELOPE_OVERHEAD)
        .context("MAX_PACKAGE_BYTES is smaller than the envelope overhead")?;
    let u32_cap = usize::try_from(u32::MAX).unwrap_or(usize::MAX);
    Ok(budget.min(u32_cap))
}

fn build_header(image: &[u8], sequence: u64) -> Result<[u8; HEADER_LEN]> {
    if sequence == 0 {
        bail!("sequence must be positive (greater than 0)");
    }
    let max_image = max_image_bytes()?;
    if image.len() > max_image {
        bail!(
            "image size {} bytes exceeds maximum payload size {max_image} bytes",
            image.len()
        );
    }
    let payload_len = u32::try_from(image.len()).context("image length does not fit in u32")?;
    let digest = Sha256::digest(image);

    let mut header = [0u8; HEADER_LEN];
    header[0..8].copy_from_slice(MAGIC);
    header[8..16].copy_from_slice(&sequence.to_le_bytes());
    header[16..20].copy_from_slice(&payload_len.to_le_bytes());
    header[20..52].copy_from_slice(digest.as_slice());
    Ok(header)
}

fn assemble_package(image: &[u8], sequence: u64, signature: &[u8]) -> Result<Vec<u8>> {
    let header = build_header(image, sequence)?;
    let signature: &[u8; SIGNATURE_LEN] = signature.try_into().map_err(|_| {
        anyhow::anyhow!(
            "signature must be exactly {SIGNATURE_LEN} raw bytes, got {} bytes",
            signature.len()
        )
    })?;
    let total_len = ENVELOPE_OVERHEAD
        .checked_add(image.len())
        .context("package length overflows usize")?;
    if total_len > mpt_maintenance::package::MAX_PACKAGE_BYTES {
        bail!(
            "package size {total_len} bytes exceeds maximum {} bytes",
            mpt_maintenance::package::MAX_PACKAGE_BYTES
        );
    }

    let mut package = Vec::with_capacity(total_len);
    package.extend_from_slice(&header);
    package.extend_from_slice(signature);
    package.extend_from_slice(image);

    mpt_maintenance::package::verify(&package, 0).map_err(|err| {
        anyhow::Error::from(err).context("maintenance package verification failed")
    })?;
    Ok(package)
}

fn is_symlink_or_reparse(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn open_regular_for_read(path: &Path, label: &str) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options
        .open(path)
        .with_context(|| format!("failed to open {label} '{}'", path.display()))
}

fn read_bounded_regular_file(path: &Path, max_bytes: usize, label: &str) -> Result<Vec<u8>> {
    if path.as_os_str().is_empty() {
        bail!("{label} path must not be empty");
    }
    let pre_meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect {label} '{}'", path.display()))?;
    if is_symlink_or_reparse(&pre_meta) {
        bail!(
            "refusing to follow symbolic link {label} '{}'",
            path.display()
        );
    }
    if !pre_meta.file_type().is_file() {
        bail!("{label} '{}' is not a regular file", path.display());
    }
    let pre_len = pre_meta.len();
    if pre_len > max_bytes as u64 {
        bail!(
            "{label} '{}' is {pre_len} bytes, exceeding maximum {max_bytes} bytes",
            path.display()
        );
    }

    let file = open_regular_for_read(path, label)?;
    let open_meta = file
        .metadata()
        .with_context(|| format!("failed to read metadata for {label} '{}'", path.display()))?;
    if is_symlink_or_reparse(&open_meta) {
        bail!(
            "refusing to follow symbolic link {label} '{}'",
            path.display()
        );
    }
    if !open_meta.file_type().is_file() {
        bail!("{label} '{}' is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if open_meta.dev() != pre_meta.dev() || open_meta.ino() != pre_meta.ino() {
            bail!(
                "{label} '{}' changed while opening; refusing potentially redirected input",
                path.display()
            );
        }
    }
    let open_len = open_meta.len();
    if open_len > max_bytes as u64 {
        bail!(
            "{label} '{}' is {open_len} bytes, exceeding maximum {max_bytes} bytes",
            path.display()
        );
    }

    let limit_plus_one = (max_bytes as u64)
        .checked_add(1)
        .context("maximum read size overflows u64")?;
    let initial_cap = usize::try_from(open_len).unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    file.take(limit_plus_one)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read {label} '{}'", path.display()))?;
    if buf.len() > max_bytes {
        bail!(
            "{label} '{}' exceeded maximum allowed size of {max_bytes} bytes while reading",
            path.display()
        );
    }
    Ok(buf)
}

fn ensure_output_absent(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("output path must not be empty");
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                bail!("refusing to overwrite symbolic link '{}'", path.display());
            }
            bail!("refusing to overwrite existing path '{}'", path.display());
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("failed to inspect output path '{}'", path.display()))
        }
    }
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    ensure_output_absent(path)?;

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let mut file = options
        .open(path)
        .with_context(|| format!("failed to create new output file '{}'", path.display()))?;

    if let Err(err) = file
        .write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err)
            .with_context(|| format!("failed to write output file '{}'", path.display()));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let base = std::env::temp_dir();
            let pid = std::process::id();
            loop {
                let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("mpt-maintenance-envelope-{label}-{pid}-{id}"));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("failed to create temp dir '{}': {err}", path.display()),
                }
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn os_args(items: &[&OsStr]) -> Vec<OsString> {
        items.iter().map(|item| item.to_os_string()).collect()
    }

    #[test]
    fn offline_header_matches_maintenance_verifier() {
        assert_eq!(
            mpt_maintenance::package::MAX_PACKAGE_BYTES,
            32 * 1024 * 1024
        );

        let dir = TempDir::new("header-verifier");
        let image_path = dir.path().join("image.bin");
        let header_path = dir.path().join("header.bin");
        let sig_path = dir.path().join("sig.bin");
        let package_path = dir.path().join("package.bin");

        let image = b"hello";
        std::fs::write(&image_path, image).expect("write image");

        let prepare_args = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("prepare"),
            image_path.as_os_str(),
            OsStr::new("42"),
            header_path.as_os_str(),
        ]);
        run_cli(&prepare_args).expect("prepare should succeed");

        let header = std::fs::read(&header_path).expect("read prepared header");
        assert_eq!(header.len(), HEADER_LEN);

        // SHA-256("hello") = 2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824
        let mut expected = [0u8; HEADER_LEN];
        expected[0..8].copy_from_slice(b"MPTMNT01");
        expected[8..16].copy_from_slice(&[0x2a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        expected[16..20].copy_from_slice(&[0x05, 0x00, 0x00, 0x00]);
        expected[20..52].copy_from_slice(&[
            0x2c, 0xf2, 0x4d, 0xba, 0x5f, 0xb0, 0xa3, 0x0e, 0x26, 0xe8, 0x3b, 0x2a, 0xc5, 0xb9,
            0xe2, 0x9e, 0x1b, 0x16, 0x1e, 0x5c, 0x1f, 0xa7, 0x42, 0x5e, 0x73, 0x04, 0x33, 0x62,
            0x93, 0x8b, 0x98, 0x24,
        ]);
        assert_eq!(header.as_slice(), expected.as_slice());

        // Multi-byte little-endian check for sequence and payload length.
        let payload: Vec<u8> = (0u16..300).map(|i| (i & 0xff) as u8).collect();
        let multi_header = build_header(&payload, 0x0102_0304_0506_0708).expect("multi header");
        assert_eq!(&multi_header[0..8], b"MPTMNT01");
        assert_eq!(
            &multi_header[8..16],
            &[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]
        );
        assert_eq!(&multi_header[16..20], &[0x2c, 0x01, 0x00, 0x00]);
        assert_eq!(&multi_header[20..52], Sha256::digest(&payload).as_slice());

        let invalid_sig = [0xa5u8; SIGNATURE_LEN];
        let mut bad_package = Vec::with_capacity(ENVELOPE_OVERHEAD + image.len());
        bad_package.extend_from_slice(&header);
        bad_package.extend_from_slice(&invalid_sig);
        bad_package.extend_from_slice(image);
        assert!(mpt_maintenance::package::verify(&bad_package, 0).is_err());

        std::fs::write(&sig_path, invalid_sig).expect("write invalid signature");
        let assemble_args = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("assemble"),
            image_path.as_os_str(),
            OsStr::new("42"),
            sig_path.as_os_str(),
            package_path.as_os_str(),
        ]);
        assert!(run_cli(&assemble_args).is_err());
        assert!(!package_path.exists());
    }

    #[test]
    fn rejects_invalid_and_wrong_length_signatures() {
        let dir = TempDir::new("bad-sigs");
        let image_path = dir.path().join("image.bin");
        std::fs::write(&image_path, b"deterministic-payload").expect("write image");

        let cases = [
            ("short.sig", vec![0x11u8; SIGNATURE_LEN - 1]),
            ("long.sig", vec![0x22u8; SIGNATURE_LEN + 1]),
            ("zeros.sig", vec![0x00u8; SIGNATURE_LEN]),
        ];

        for (name, bytes) in cases {
            let sig_path = dir.path().join(name);
            let package_path = dir.path().join(format!("{name}.pkg"));
            std::fs::write(&sig_path, bytes).expect("write sig");

            let args = os_args(&[
                OsStr::new("mpt-maintenance-envelope"),
                OsStr::new("assemble"),
                image_path.as_os_str(),
                OsStr::new("1"),
                sig_path.as_os_str(),
                package_path.as_os_str(),
            ]);
            assert!(run_cli(&args).is_err(), "expected failure for {name}");
            assert!(!package_path.exists(), "output created for {name}");
        }
    }

    #[test]
    fn validates_positive_decimal_sequences() {
        assert_eq!(parse_sequence(OsStr::new("1")).expect("1"), 1);
        assert_eq!(parse_sequence(OsStr::new("42")).expect("42"), 42);
        assert_eq!(
            parse_sequence(OsStr::new("18446744073709551615")).expect("u64::MAX"),
            u64::MAX
        );

        for bad in [
            "",
            "0",
            "+1",
            "-1",
            " 1",
            "1 ",
            "1a",
            "18446744073709551616",
        ] {
            assert!(
                parse_sequence(OsStr::new(bad)).is_err(),
                "expected rejection for {bad:?}"
            );
        }
        assert!(build_header(b"hello", 0).is_err());
    }

    #[test]
    fn rejects_overwrite_and_non_regular_inputs() {
        let dir = TempDir::new("overwrite");
        let image_path = dir.path().join("image.bin");
        let sig_path = dir.path().join("sig.bin");
        let header_path = dir.path().join("existing-header.bin");
        let package_path = dir.path().join("existing-package.bin");
        let subdir = dir.path().join("subdir");

        std::fs::write(&image_path, b"payload").expect("write image");
        std::fs::write(&sig_path, [0x5au8; SIGNATURE_LEN]).expect("write sig");
        std::fs::write(&header_path, b"keep-header").expect("write header sentinel");
        std::fs::write(&package_path, b"keep-package").expect("write package sentinel");
        std::fs::create_dir(&subdir).expect("create subdir");

        let prepare_overwrite = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("prepare"),
            image_path.as_os_str(),
            OsStr::new("1"),
            header_path.as_os_str(),
        ]);
        assert!(run_cli(&prepare_overwrite).is_err());
        assert_eq!(std::fs::read(&header_path).expect("read"), b"keep-header");

        let assemble_overwrite = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("assemble"),
            image_path.as_os_str(),
            OsStr::new("1"),
            sig_path.as_os_str(),
            package_path.as_os_str(),
        ]);
        assert!(run_cli(&assemble_overwrite).is_err());
        assert_eq!(std::fs::read(&package_path).expect("read"), b"keep-package");

        let new_header = dir.path().join("new-header.bin");
        let prepare_dir = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("prepare"),
            subdir.as_os_str(),
            OsStr::new("1"),
            new_header.as_os_str(),
        ]);
        assert!(run_cli(&prepare_dir).is_err());

        let new_package = dir.path().join("new-package.bin");
        let assemble_sig_dir = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("assemble"),
            image_path.as_os_str(),
            OsStr::new("1"),
            subdir.as_os_str(),
            new_package.as_os_str(),
        ]);
        assert!(run_cli(&assemble_sig_dir).is_err());

        assert!(ensure_output_absent(Path::new("")).is_err());
    }

    #[test]
    fn bounded_read_enforces_limit() {
        let dir = TempDir::new("bounded");
        let file = dir.path().join("data.bin");
        let data = [0x3cu8; 16];
        std::fs::write(&file, data).expect("write data");

        assert_eq!(
            read_bounded_regular_file(&file, 16, "fixture").expect("exact limit"),
            data
        );
        assert!(read_bounded_regular_file(&file, 15, "fixture").is_err());
    }

    #[test]
    fn rejects_bad_cli_invocations() {
        for argv in [
            vec!["mpt-maintenance-envelope"],
            vec!["mpt-maintenance-envelope", "sign", "a", "1", "b"],
            vec!["mpt-maintenance-envelope", "prepare", "a", "1"],
            vec!["mpt-maintenance-envelope", "prepare", "a", "1", "b", "c"],
            vec!["mpt-maintenance-envelope", "assemble", "a", "1", "b"],
            vec![
                "mpt-maintenance-envelope",
                "assemble",
                "a",
                "1",
                "b",
                "c",
                "d",
            ],
        ] {
            let args: Vec<OsString> = argv.into_iter().map(OsString::from).collect();
            assert!(run_cli(&args).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_inputs_and_outputs() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("symlinks");
        let real_image = dir.path().join("real-image.bin");
        let real_sig = dir.path().join("real.sig");
        let existing_target = dir.path().join("existing.bin");
        let link_image = dir.path().join("link-image.bin");
        let link_sig = dir.path().join("link.sig");
        let link_existing_out = dir.path().join("link-existing-out.bin");
        let link_dangling_out = dir.path().join("link-dangling-out.bin");
        let fresh_out = dir.path().join("fresh.bin");

        std::fs::write(&real_image, b"image-bytes").expect("write real image");
        std::fs::write(&real_sig, [0x77u8; SIGNATURE_LEN]).expect("write real sig");
        std::fs::write(&existing_target, b"untouched").expect("write existing target");

        symlink(&real_image, &link_image).expect("symlink image");
        symlink(&real_sig, &link_sig).expect("symlink sig");
        symlink(&existing_target, &link_existing_out).expect("symlink existing out");
        symlink(dir.path().join("does-not-exist.bin"), &link_dangling_out)
            .expect("symlink dangling out");

        let prepare_link_in = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("prepare"),
            link_image.as_os_str(),
            OsStr::new("1"),
            fresh_out.as_os_str(),
        ]);
        assert!(run_cli(&prepare_link_in).is_err());
        assert!(!fresh_out.exists());

        let prepare_link_out = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("prepare"),
            real_image.as_os_str(),
            OsStr::new("1"),
            link_existing_out.as_os_str(),
        ]);
        assert!(run_cli(&prepare_link_out).is_err());
        assert_eq!(std::fs::read(&existing_target).expect("read"), b"untouched");

        let prepare_dangling_out = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("prepare"),
            real_image.as_os_str(),
            OsStr::new("1"),
            link_dangling_out.as_os_str(),
        ]);
        assert!(run_cli(&prepare_dangling_out).is_err());
        assert!(!dir.path().join("does-not-exist.bin").exists());

        let assemble_link_sig = os_args(&[
            OsStr::new("mpt-maintenance-envelope"),
            OsStr::new("assemble"),
            real_image.as_os_str(),
            OsStr::new("1"),
            link_sig.as_os_str(),
            fresh_out.as_os_str(),
        ]);
        assert!(run_cli(&assemble_link_sig).is_err());
        assert!(!fresh_out.exists());
    }
}
