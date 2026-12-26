//! Installation-only entry point. The normal app, its updater and managed
//! tools never call ShellExecute with the elevation verb.
use super::{
    INBOX, PAYLOAD, read_file, regular_dir, scm,
    security::{self, ok, wide},
    write_new,
};
use crate::{
    package::{MAX_PACKAGE_BYTES, verify},
    policy::*,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env, fs, io,
    os::windows::{ffi::OsStringExt, process::CommandExt},
    path::Path,
    process::{Command, Stdio},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, WAIT_OBJECT_0},
    System::{
        SystemInformation::GetSystemDirectoryW,
        Threading::{CREATE_NO_WINDOW, GetExitCodeProcess, INFINITE, WaitForSingleObject},
    },
    UI::{
        Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
        WindowsAndMessaging::SW_HIDE,
    },
};

pub(super) fn elevate_once(exe: &Path, owner: &str) -> Result<()> {
    ensure!(
        valid_owner(owner) && exe.file_name() == Some(EXE.as_ref()),
        "安装程序信息无效"
    );
    let file = wide(exe);
    let verb = wide("runas");
    let params = wide(format!("--install-for {owner}"));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpFile: file.as_ptr(),
        lpVerb: verb.as_ptr(),
        lpParameters: params.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    unsafe {
        ok(ShellExecuteExW(&mut info)).context("Windows 安装确认已结束")?;
        ensure!(!info.hProcess.is_null(), "安装进程未启动");
        let mut code = 0;
        let done = WaitForSingleObject(info.hProcess, INFINITE);
        let result = ok(GetExitCodeProcess(info.hProcess, &mut code));
        CloseHandle(info.hProcess);
        result?;
        ensure!(
            done == WAIT_OBJECT_0 && code == 0,
            "Windows 组件准备未完成 ({code})"
        );
    }
    Ok(())
}

fn retire_legacy_hotkey() -> Result<()> {
    const TASK: &str = r"\MyPowerTools WinSpace Shift";
    let old =
        security::program_files()?.join(r"MyPowerTools\InputRemap\MyPowerTools.InputRemapHost.exe");
    if !old.try_exists()? {
        return Ok(());
    }
    let mut buf = [0u16; 1024];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    ensure!(n > 0 && n < buf.len(), "无法读取系统目录");
    let sys = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
    let exe = sys.join("schtasks.exe");
    let run = |args: &[&str]| -> io::Result<std::process::Output> {
        Command::new(&exe)
            .args(args)
            .current_dir(&sys)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
    };
    let result = run(&["/Query", "/TN", TASK, "/XML"])?;
    if !result.status.success() {
        return Ok(());
    }
    let xml = if result.stdout.starts_with(&[255, 254]) || result.stdout.get(1) == Some(&0) {
        String::from_utf16_lossy(
            &result
                .stdout
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect::<Vec<_>>(),
        )
    } else {
        String::from_utf8_lossy(&result.stdout).into_owned()
    };
    let expected = format!("<Command>{}</Command>", old.display()).to_ascii_lowercase();
    let xml = xml
        .to_ascii_lowercase()
        .replace("&quot;", "")
        .replace('"', "");
    ensure!(
        xml.matches("<command>").count() == 1 && xml.contains(&expected),
        "已保留另一个同名计划任务"
    );
    let changed = run(&["/Change", "/TN", TASK, "/Disable"])?;
    ensure!(changed.status.success(), "原快捷键助手仍在运行");
    match run(&["/End", "/TN", TASK]) {
        Ok(output) if output.status.success() => {}
        _ => {
            let _ = run(&["/Change", "/TN", TASK, "/Enable"]);
            bail!("原快捷键助手未正常退出");
        }
    }
    Ok(())
}

pub(super) fn install(d: &Path, owner: &str) -> Result<()> {
    ensure!(valid_owner(owner), "用户标识无效");
    let source = env::current_exe()?;
    ensure!(source.file_name() == Some(EXE.as_ref()), "安装源名称无效");
    let initial = read_file(&source, MAX_PACKAGE_BYTES)?;
    let package = source.with_file_name(UPDATE);
    let mut sequence = FIRST_SEQUENCE;
    if package.try_exists()? {
        let bytes = read_file(&package, MAX_PACKAGE_BYTES)?;
        let candidate = verify(&bytes, 0)?;
        ensure!(initial == candidate.image, "安装文件校验失败");
        sequence = candidate.sequence;
    }
    let initial_record = Enrollment::for_image(owner, sequence, &initial)?;
    let product = d.parent().context("系统目录无效")?;
    if !product.try_exists()? {
        fs::create_dir(product)?;
    }
    regular_dir(product)?;
    ensure!(scm::open(d)?.is_none(), "此设备已登记");
    // Never take over an existing directory, service or unrelated task.
    fs::create_dir(d).context("建立独立维护目录")?;
    let result = (|| -> Result<()> {
        regular_dir(d)?;
        let service = scm::register(d, owner)?;
        let prepared = (|| -> Result<()> {
            security::install_acls(d, owner)?;
            write_new(&d.join(EXE), &initial)?;
            ensure!(
                initial_record.matches_file(&d.join(EXE))?,
                "系统组件写入不完整"
            );
            write_new(&d.join(RECEIPT), &serde_json::to_vec(&initial_record)?)?;
            service.check()?;
            let installed = d
                .join(PAYLOAD)
                .join(format!("mpt-maintenance-{sequence}.exe"));
            ensure!(
                initial_record.matches_file(&installed)?,
                "受保护组件自检失败"
            );
            retire_legacy_hotkey()?;
            Ok(())
        })();
        if prepared.is_err() {
            service.undo_new();
        }
        prepared
    })();
    if let Err(e) = result {
        // Only undo files from this new transaction. Never recursively delete
        // anything under an inbox or any previous installation.
        if regular_dir(d).is_ok() {
            if regular_dir(&d.join(PAYLOAD)).is_ok() {
                let _ = fs::remove_file(
                    d.join(PAYLOAD)
                        .join(format!("mpt-maintenance-{sequence}.exe")),
                );
            }
            for name in [RECEIPT, EXE] {
                let _ = fs::remove_file(d.join(name));
            }
            for name in [INBOX, PAYLOAD] {
                let _ = fs::remove_dir(d.join(name));
            }
            let _ = fs::remove_dir(d);
        }
        bail!("安装已回滚: {e:#}")
    }
    Ok(())
}
