use crate::policy::{SERVICE, valid_owner};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::{OsStr, OsString, c_void},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        DACL_SECURITY_INFORMATION, GetTokenInformation, LookupAccountNameW,
        PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::{
        Com::CoTaskMemFree,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
    UI::Shell::{FOLDERID_ProgramFilesX64, SHGetKnownFolderPath},
};

pub(super) fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

pub(super) fn ok(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) unsafe fn wide_string(p: *const u16) -> Result<OsString> {
    ensure!(!p.is_null(), "空 Windows 字符串");
    for n in 0..32768 {
        // SAFETY: caller supplies the non-null NUL-terminated string
        // returned by the documented Windows API.
        unsafe {
            if *p.add(n) == 0 {
                return Ok(OsString::from_wide(std::slice::from_raw_parts(p, n)));
            }
        }
    }
    bail!("Windows 字符串过长")
}

pub(super) fn program_files() -> Result<PathBuf> {
    unsafe {
        let mut raw = ptr::null_mut();
        let hr = SHGetKnownFolderPath(&FOLDERID_ProgramFilesX64, 0, ptr::null_mut(), &mut raw);
        ensure!(hr >= 0, "系统目录解析失败 {hr:#x}");
        let name = wide_string(raw);
        CoTaskMemFree(raw.cast());
        let dir = PathBuf::from(name?);
        ensure!(dir.is_absolute(), "系统目录无效");
        Ok(dir)
    }
}

fn sid_string(sid: *mut c_void) -> Result<String> {
    unsafe {
        let mut raw = ptr::null_mut();
        ok(ConvertSidToStringSidW(sid, &mut raw))?;
        let value = wide_string(raw);
        LocalFree(raw.cast());
        value?
            .into_string()
            .map_err(|_| anyhow::anyhow!("无效的 Windows SID"))
    }
}

pub(super) fn current_sid() -> Result<String> {
    unsafe {
        let mut token = ptr::null_mut();
        ok(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        let mut buf = [0usize; 128];
        let mut len = 0;
        let result = ok(GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut len,
        ));
        CloseHandle(token);
        result.context("读取用户标识")?;
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let sid = sid_string(user.User.Sid)?;
        ensure!(valid_owner(&sid), "需要已登录的 Windows 桌面账户");
        Ok(sid)
    }
}

// The SCM issues a dedicated service SID. The agent does not run as
// LocalSystem and does not receive access to any other application's files.
pub(super) fn service_sid() -> Result<String> {
    let mut sid = [0usize; 16];
    let mut cb = std::mem::size_of_val(&sid) as u32;
    let mut domain = [0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut kind = 0;
    let name = wide(format!(r"NT SERVICE\{SERVICE}"));
    unsafe {
        ok(LookupAccountNameW(
            ptr::null(),
            name.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut cb,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        ))
        .context("解析维护服务标识")?;
    }
    let text = sid_string(sid.as_mut_ptr().cast())?;
    ensure!(text.starts_with("S-1-5-80-"), "维护服务标识无效");
    Ok(text)
}

pub(super) struct Descriptor(pub(super) *mut c_void);
impl Descriptor {
    pub(super) fn parse(sddl: &str) -> Result<Self> {
        let mut sd = ptr::null_mut();
        unsafe {
            ok(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(sddl).as_ptr(),
                1,
                &mut sd,
                ptr::null_mut(),
            ))?;
        }
        Ok(Self(sd))
    }
    pub(super) fn set_directory(&self, path: &Path) -> Result<()> {
        super::regular_dir(path)?;
        unsafe {
            ok(SetFileSecurityW(
                wide(path).as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                self.0,
            ))?;
        }
        Ok(())
    }
}
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

pub(super) fn install_acls(dir: &Path, owner: &str) -> Result<()> {
    ensure!(valid_owner(owner), "用户标识无效");
    let sid = service_sid()?;
    // The service can update Payload, never the immutable bootstrap or enrollment.
    let fixed = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
    Descriptor::parse(&format!(
        "{fixed}(A;OICI;0x1200a9;;;{sid})(A;OICI;0x1200a9;;;BU)"
    ))?
    .set_directory(dir)?;
    let payload = dir.join("Payload");
    std::fs::create_dir(&payload)?;
    Descriptor::parse(&format!(
        "{fixed}(A;OICI;0x1301bf;;;{sid})(A;OICI;0x1200a9;;;BU)"
    ))?
    .set_directory(&payload)?;
    let inbox = dir.join("Inbox");
    std::fs::create_dir(&inbox)?;
    // New files only. No FILE_ADD_SUBDIRECTORY or DELETE on Inbox itself.
    Descriptor::parse(&format!(
        "{fixed}(A;OICI;0x1200a9;;;{sid})(A;;0x1200ab;;;{owner})(A;OIIO;0x1301bf;;;{owner})"
    ))?
    .set_directory(&inbox)?;
    Ok(())
}
