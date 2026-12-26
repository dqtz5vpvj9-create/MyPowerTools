//! A one-time installer enrolls an on-demand LocalService agent. No helper
//! listens on a network port. Only a fixed-size, publisher-signed component
//! can pass from the unprivileged inbox to the protected payload directory.
mod scm;
mod security;
mod setup;

use crate::{
    package::{MAX_PACKAGE_BYTES, verify},
    policy::*,
};
use anyhow::{Context, Result, bail, ensure};
use security::{ok, wide};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

const PAYLOAD: &str = "Payload";
const INBOX: &str = "Inbox";
const ACTIVE: &str = "active.mpt";
const DIAGNOSTIC_EXIT: i32 = 24;

fn regular_dir(dir: &Path) -> Result<()> {
    let attr = fs::symlink_metadata(dir)?;
    ensure!(
        attr.is_dir() && attr.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "系统组件目录异常"
    );
    Ok(())
}

fn dir() -> Result<PathBuf> {
    let root = security::program_files()?;
    regular_dir(&root)?;
    let product = root.join("MyPowerTools");
    if product.try_exists()? {
        regular_dir(&product)?;
    }
    let target = product.join("Maintenance");
    if target.try_exists()? {
        regular_dir(&target)?;
    }
    Ok(target)
}

fn read_file(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && meta.len() > 0
            && meta.len() <= cap as u64,
        "组件文件格式异常"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(cap as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() == meta.len() as usize, "组件读取不完整");
    Ok(bytes)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

// In the protected payload directory staging paths are fixed, never taken
// from a package. A power loss before the final rename preserves the old file.
fn publish(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    regular_dir(dir)?;
    let tmp = dir.join(format!(".{name}.new"));
    if tmp.try_exists()? {
        let meta = tmp.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "暂存文件异常"
        );
        fs::remove_file(&tmp)?;
    }
    write_new(&tmp, data)?;
    unsafe {
        ok(MoveFileExW(
            wide(&tmp).as_ptr(),
            wide(dir.join(name)).as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        ))?;
    }
    Ok(())
}

fn receipt(d: &Path) -> Result<Enrollment> {
    let record: Enrollment = serde_json::from_slice(&read_file(&d.join(RECEIPT), 4096)?)?;
    record.validate()?;
    ensure!(record.matches_file(&d.join(EXE))?, "初始维护程序校验失败");
    Ok(record)
}

fn current_sequence(d: &Path, initial: &Enrollment) -> Result<u64> {
    let payload = d.join(PAYLOAD);
    regular_dir(&payload)?;
    if !payload.join(ACTIVE).try_exists()? {
        return Ok(initial.sequence);
    }
    let bytes = read_file(&payload.join(ACTIVE), MAX_PACKAGE_BYTES)?;
    Ok(verify(&bytes, initial.sequence)?.sequence)
}

fn store_verified_image(payload: &Path, packaged: &[u8], sequence: u64) -> Result<()> {
    let name = format!("mpt-maintenance-{sequence}.exe");
    let target = payload.join(&name);
    if !target.try_exists()?
        || read_file(&target, MAX_PACKAGE_BYTES).ok().as_deref() != Some(packaged)
    {
        publish(payload, &name, packaged)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ)
        .open(&target)?;
    // Hold the verified image without write/delete sharing through the probe.
    ensure!(
        read_file(&target, MAX_PACKAGE_BYTES)? == packaged,
        "维护程序写入校验失败"
    );
    let mut child = Command::new(&target)
        .arg("--component-check")
        .current_dir(payload)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .spawn()?;
    let started = Instant::now();
    loop {
        if let Some(result) = child.try_wait()? {
            ensure!(result.success(), "新组件自检失败");
            break;
        }
        if started.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("组件检查超时");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(file);
    Ok(())
}

fn check_and_apply() -> Result<()> {
    let d = dir()?;
    let record = receipt(&d)?;
    let payload = d.join(PAYLOAD);
    let inbox = d.join(INBOX);
    regular_dir(&payload)?;
    regular_dir(&inbox)?;
    let active = payload.join(ACTIVE);
    let existing = if active.try_exists()? {
        Some(read_file(&active, MAX_PACKAGE_BYTES)?)
    } else {
        None
    };
    let version = match &existing {
        Some(b) => verify(b, record.sequence)?.sequence,
        None => record.sequence,
    };
    let incoming = inbox.join(UPDATE);
    if incoming.try_exists()? {
        let bytes = read_file(&incoming, MAX_PACKAGE_BYTES)?;
        // Recheck with the embedded key even though the desktop already
        // checked. The inbox can have changed since the client wrote it.
        if existing.as_ref() != Some(&bytes) {
            let candidate = verify(&bytes, version)?;
            store_verified_image(&payload, candidate.image, candidate.sequence)?;
            publish(&payload, ACTIVE, &bytes)?;
            ensure!(
                current_sequence(&d, &record)? == candidate.sequence,
                "更新版本校验失败"
            );
            return Ok(());
        }
    }
    if let Some(raw) = existing {
        let installed = verify(&raw, record.sequence)?;
        store_verified_image(&payload, installed.image, installed.sequence)?;
    } else {
        // The one-time UAC-approved image remains the trusted baseline.
        let baseline = read_file(&d.join(EXE), MAX_PACKAGE_BYTES)?;
        store_verified_image(&payload, &baseline, record.sequence)?;
    }
    Ok(())
}

fn maintain(d: &Path, handle: &scm::Handle, source: Option<&Path>) -> Result<()> {
    let record = receipt(d)?;
    ensure!(
        record.owner == security::current_sid()?,
        "当前登录用户与安装记录不一致"
    );
    let inbox = d.join(INBOX);
    regular_dir(&inbox)?;
    let active = current_sequence(d, &record)?;
    let expected = match source {
        Some(src) => {
            let bytes = read_file(src, MAX_PACKAGE_BYTES)?;
            let pkg = verify(&bytes, 0)?;
            if pkg.sequence > active {
                publish(&inbox, UPDATE, &bytes)?;
                pkg.sequence
            } else {
                let same = if active == record.sequence {
                    read_file(&d.join(EXE), MAX_PACKAGE_BYTES)? == pkg.image
                } else {
                    read_file(&d.join(PAYLOAD).join(ACTIVE), MAX_PACKAGE_BYTES)? == bytes
                };
                ensure!(pkg.sequence == active && same, "维护包版本已过期");
                active
            }
        }
        None => active,
    };
    let pending = inbox.join(UPDATE);
    // A cancelled or interrupted desktop copy cannot repeatedly break later
    // checks. Never process an unrequested inbox file during a health check.
    if expected == active && pending.try_exists()? {
        fs::remove_file(&pending)?;
    }
    let result = handle.check();
    if expected != active && pending.try_exists()? {
        let _ = fs::remove_file(&pending);
    }
    result?;
    ensure!(
        current_sequence(d, &record)? == expected,
        "受保护版本未通过验收"
    );
    Ok(())
}

pub(crate) fn verified_sequence() -> Result<u64> {
    let d = dir()?;
    let record = receipt(&d)?;
    ensure!(
        record.owner == security::current_sid()? && scm::open(&d)?.is_some(),
        "维护登记异常"
    );
    let seq = current_sequence(&d, &record)?;
    let image = d.join(PAYLOAD).join(format!("mpt-maintenance-{seq}.exe"));
    ensure!(image.is_file(), "维护程序需要修复");
    if seq == record.sequence {
        ensure!(record.matches_file(&image)?, "组件检查失败");
    } else {
        let signed = read_file(&d.join(PAYLOAD).join(ACTIVE), MAX_PACKAGE_BYTES)?;
        ensure!(
            read_file(&image, MAX_PACKAGE_BYTES)? == verify(&signed, record.sequence)?.image,
            "组件检查失败"
        );
    }
    Ok(seq)
}

// Called only by the native updater after package and layout verification.
// This entry never requests elevation, even if the machine is not enrolled.
pub(crate) fn apply_signed_update(root: &Path) -> Result<()> {
    let package = root.join(UPDATE);
    if !package.try_exists()? {
        return Ok(());
    }
    let bytes = read_file(&package, MAX_PACKAGE_BYTES)?;
    let verified = verify(&bytes, 0)?;
    ensure!(
        read_file(&root.join(EXE), MAX_PACKAGE_BYTES)? == verified.image,
        "维护包与当前版本不匹配"
    );
    let d = dir()?;
    let handle = scm::open(&d)?.context("维护登记异常")?;
    maintain(&d, &handle, Some(&package))
}

fn run() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let verb = args.first().and_then(|s| s.to_str()).unwrap_or("");
    if verb == "--component-check" && args.len() == 1 {
        let image = env::current_exe()?;
        let payload = dir()?.join(PAYLOAD);
        regular_dir(&payload)?;
        ensure!(
            image.parent().context("组件路径无效")?.canonicalize()? == payload.canonicalize()?,
            "组件路径不匹配"
        );
        let _ = receipt(&dir()?)?;
        return Ok(());
    }
    if verb == "--service" && args.len() == 1 {
        return scm::dispatch();
    }
    let d = dir()?;
    if verb == "--install-for" && args.len() == 2 {
        let owner = args[1].to_str().context("安装用户标识不正确")?;
        return setup::install(&d, owner);
    }
    if verb == "--status" && args.len() == 1 {
        let seq = verified_sequence()?;
        println!("{{\"enrolled\":true,\"sequence\":{seq}}}");
        return Ok(());
    }
    if verb == "--preflight" && args.len() == 1 {
        let _ = security::current_sid()?;
        let registered = scm::open(&d)?;
        match plan(true, registered.is_some(), d.join(RECEIPT).try_exists()?) {
            InstallPlan::Enroll => {
                ensure!(!d.try_exists()?, "保留已有维护目录");
                // The virtual account is published by the SCM at registration.
                // LookupAccountNameW fails for that name before CreateServiceW.
                println!("first-install");
            }
            InstallPlan::Reuse => {
                let _ = verified_sequence()?;
                println!("reuse");
            }
            InstallPlan::Recover => bail!("维护登记需恢复"),
        }
        return Ok(());
    }
    let install = verb == "--ensure" && args.len() == 1;
    let update = verb == "--update" && args.len() == 1;
    ensure!(
        install || update,
        "用法: mpt-maintenance --ensure | --update | --status"
    );
    let exe = env::current_exe()?;
    let package = exe.with_file_name(UPDATE);
    let source = if package.try_exists()? {
        // Fail before UAC on a broken or foreign package.
        let bytes = read_file(&package, MAX_PACKAGE_BYTES)?;
        let verified = verify(&bytes, 0)?;
        ensure!(
            read_file(&exe, MAX_PACKAGE_BYTES)? == verified.image,
            "维护包与安装程序不匹配"
        );
        Some(package.as_path())
    } else {
        None
    };
    let registered = scm::open(&d)?;
    match plan(install, registered.is_some(), d.join(RECEIPT).try_exists()?) {
        InstallPlan::Enroll => {
            let owner = security::current_sid()?;
            setup::elevate_once(&exe, &owner)?;
            let handle = scm::open(&d)?.context("安装未完成")?;
            maintain(&d, &handle, source)
        }
        InstallPlan::Reuse => maintain(&d, &registered.context("维护状态改变")?, source),
        InstallPlan::Recover => bail!("维护登记异常，保留当前版本"),
    }
}

pub(super) fn entry() -> i32 {
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e:#}");
            if let Some(ioerr) = e.downcast_ref::<io::Error>() {
                if let Some(code) = ioerr.raw_os_error() {
                    return code;
                }
            }
            DIAGNOSTIC_EXIT
        }
    }
}
